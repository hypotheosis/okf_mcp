# OKF MCP Server, concept attachments: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. In this project each task is one GitHub sub-issue and one PR (`github-issue-to-pr`).

> **Builds on `main` at `5c46e824`** (PR #1363).

**Goal:** People can ask an agent to attach supporting files to a concept and fetch them later. Attachments are versioned with the catalog (changesets, history, revert, export). Their bytes live in an S3-compatible bucket, or a local directory, chosen per catalog through registered buckets, like stores.

**Architecture:**
- **An attachment is a document of kind `attachment`** at `<concept stem>.files/<filename>`, whose content is a JSON manifest. It is staged, published and reverted through the existing `documents`, `changeset_entries` and `revisions` tables and `write::apply`.
- **`src/attachments/`** (new) owns everything else:
  - tokens, manifests and path rules;
  - the `AttachmentStore` trait with S3, filesystem and in-memory backends;
  - the `Buckets` registry;
  - the ingest pipeline, purge and the housekeeping sweep.
- **Routes** `PUT /attachments/upload/{token}` and `GET /attachments/download/{token}` sit outside the keyed router: the token is the credential, and redemption re-checks the user's access.
- **Buckets are account-database rows.** A catalog's bucket is fixed at creation (`catalogs.bucket`), from its store's bucket, else `default`.

**Tech Stack:** Rust 2021 on the existing axum 0.8 / sqlx 0.9 / rmcp / tokio / apalis stack, with `ring` (HMAC), `sha2`, `base64` and `secrecy` already in the tree. New dependencies:
- `uuid` with features `v4` and `serde`, plus sqlx's `uuid` feature, for incarnations, intent ids and purge ids (Task 1). Today `Uuid` reaches the tree only through webauthn, and sqlx cannot decode a `uuid` column;
- `unicode-normalization`, for NFC filenames (Task 1);
- `infer`, for sniffing media types (Task 8);
- `aws-sdk-s3`, on the `aws-config` chain already used by SES and the store credentials (Task 5);
- `tokio-util`'s `io-util` feature for `SyncIoBridge`, used by export (Task 13).

`tempfile` (import's spool files, Task 13) is already a dependency.

> **Corrected (issue #1372, 2026-12-01).** Task 4 also adds `bytes` as a direct dependency (`BodyStream`'s chunk type); it was already in the tree. `futures-util` (feature `alloc`) already provides `Stream`, and the filesystem backend streams with `futures_util::stream::unfold`, so `tokio-util`'s `io` feature is not needed for it.

**Spec:** `docs/superpowers/specs/2026-12-01-okf-attachments-design.md` (Decisions 1-27). Planning refined Decisions 5, 14 and 20, and the component table (P1-P9 below). The spec is corrected in the same commit as this plan.

---

## Conventions for every task

- **Branches and PRs.** Branch per task from the milestone branch, one PR per task, linked to its sub-issue. Follow `AGENTS.md` (review rounds, keeping branches current, `tools/agentic/`) and `tools/agentic/brief-common.md`.
- **TDD.** Write the failing test, run it, implement, run it, commit.
- **Gates** run only through `tools/agentic/gate.sh`: `fmt`, `lint`, `test` and `dylint` before every push. While iterating, use `gate.sh narrow <cargo test args>`. `just test` runs every test in both `OKF_TEST_STORE=same` and `separate` modes. Attachment tests must pass in both.
- **No full implementation code in this plan.** Code here is limited to what several tasks share: migration SQL, signatures of shared types, config keys and dependencies. Each task is described in prose (behaviour, edge cases, files, named tests); the implementer writes the code.
- **Code style.** Comments explain Rust-specific constructs for a Python-expert, Rust-novice reader, as in the existing code.
  - Every public item gets a doc comment with `# Arguments`, `# Returns` and `# Errors`.
  - No `.unwrap()` outside tests.
  - Errors are `OkfError` variants. Task 1 adds the attachment variants.
  - Every new function has `#[tracing::instrument(.., skip_all)]` or a reason-bearing `uninstrumented_fn` allow.
- **Privacy rules** (review checklist items for every task):
  - no credential, token or presigned URL is ever logged; a URL is logged without its query string, or not at all;
  - a bucket's name may appear in logs and metric labels, but a catalog name, filename or digest may not appear in metric labels;
  - job payloads carry ids and digests only, never file content.
- **Bounded memory.** No upload, download, export or import path holds a whole file in memory, except `attach_inline` and `get_attachment(inline)`, which are capped at `inline_max`. S3 multipart parts are at most 8 MiB, and in-flight transfers are capped (Task 8).
- **Behaviour is preserved.** With `[attachments]` absent or `enabled = false`, every existing test passes unchanged and no tool list changes.
- **Changelog.** One entry per task, `changelog/<UTC ts>-m23-task-<NN>-<slug>.md`, with `## Added`, `## Changed` and `## Notes`. Take the timestamp from `date -u +%Y%m%dT%H%M%SZ`. Task 18 also writes the milestone changelog.
  > **Corrected (issue #1369, 2026-12-01).** The name was `attachments-task-<NN>` with a `%Y-%m-%dT%H-%M-%SZ` timestamp; `tools/agentic/brief-common.md` fixes the form `m<N>-task-<NN>-<slug>` and the compact timestamp.
- **Placeholders only** in tests and docs: `example.com`, `s3.example.internal`, `alice`, buckets like `default` and `acme`, and role ARNs with account `123456789012`. No real hostnames, bucket names, account ids or names.
- **If an implementation has to differ from this plan,** fix the plan in the same PR (inline, or with a dated `> **Corrected (issue #N).**` note), then grep later tasks for the changed symbol.
- **Commit messages** end with the attribution line the coordinator gives.

## Verified facts the plan relies on (at `5c46e824`)

- **Document kinds.**
  - `DocKind` (`src/okf/snapshot.rs:61`) has `Concept`, `Index`, `Log` and `Machinery`, and is decided by name in `DocKind::of` (`:75`).
  - `documents.kind` is derived on every write by `Derived::of` and `kind_name` (`src/store/documents.rs:359-373`), and is NULL for non-markdown files.
  - The catalog schema checks `kind IN ('concept','index','log','machinery')` (`migrations/catalog/0001_baseline.sql:47`, constraint `documents_kind_check`).
- **The snapshot already holds non-markdown files** and secret-scans every file (`src/okf/snapshot.rs:1-3`). A link's `target_exists` is true for any file in the snapshot (`src/okf/analysis/links.rs:147`), so a link to a manifest's path already resolves.
- **The single write path.**
  - `write::apply` and `apply_audited` (`src/write.rs:119`, `:146`) take an op closure `FnOnce(&MemWorkspace, &OpContext) -> Result<OpOutcome, OkfError>`. The closure runs on a blocking thread after the changeset is pinned with `Access::Write` and the per-changeset write queue is taken. The op is a generic parameter `F`; there is no `Op` trait or boxed op type (Task 7 adds `OpFn`).
  - `apply` refuses touched paths outside the catalog or in machinery, and runs the secret and frontmatter rules.
  - Entries are stored by `changesets::upsert_entry` (`src/store/changesets.rs:529`).
- **Publish** is `store::publish::publish` (`src/store/publish.rs:165`), which takes the catalog advisory lock (`catalogs::lock`), writes `catalog.published` and bumps `catalogs.generation`.
- **Restructure ops** are pure functions over `MemWorkspace`:
  - `delete_concept` (`src/okf/ops/delete.rs:62`);
  - `move_concept` (`src/okf/ops/moves.rs:65`);
  - `split_concept` (`src/okf/ops/split.rs:128`);
  - their tools are in `src/mcp/restructure.rs:87-260`.
- **MCP tools** are module routers joined in `OkfServer::tools` (`src/mcp/mod.rs:355`). `OkfServer::new` removes or rewrites routes per config (`:305-330`, the `feedback` pattern). Tool docs are generated from `src/mcp/reference.rs` into `docs/reference/tools.md`.
- **HTTP.**
  - `http::router` (`src/http/mod.rs:413`) has a `keyed` group (bearer only: MCP and `archives::routes`), the `/api/v1` nest (`api::routes`, `src/http/api/mod.rs:88`) and `open` routes.
  - The reader's API is `src/http/api/browse.rs:51-60` (`/catalogs/{catalog}/concepts/{*path}`, `/documents/{*path}`, ...).
  - The provisioner allow-list is `PROVISIONER_ROUTES` (`src/http/api/mod.rs:279`).
- **Export and import.**
  - `store::export::export` (`src/store/export.rs:48`) writes a tarball to a sync `Write` on a blocking thread through `archive::write_tarball(out, &[ExportFile])` (`src/archive.rs:295`), with each file's bytes as `&[u8]`.
  - Import reads the whole tarball under `max_import_bytes` (default 64 MiB; `read_tarball`, `src/archive.rs:95`), then runs `store::import::import` (`src/store/import.rs:168`).
- **Audit.**
  - Actions are the `Action` enum built by the macro at `src/store/audit.rs:225`; strings are checked only by the regex `^[a-z]+\.[a-z_]+$` (catalog store: `catalog_audit_entries_action_check`).
  - Account `target_kind` is a CHECK list, widened `NOT VALID` and validated in a later migration (`migrations/accounts/0038_stores_audit.sql`, validated by 0039).
- **Owner notification.** `owner_notices::notify_owners(conn, catalog_id, now, brand_defaults, template)` (`src/store/owner_notices.rs`; extracted from `src/store/unlocks.rs` by issue #1383, where the template is a closure from the catalog's label to a `mail::templates::Template`) queues mail to every owner of a catalog's owner team, inside the caller's transaction.
- **Housekeeping tasks** are `enum Task` (`src/housekeeping.rs:154`): `PruneChangesets`, `PruneOauth`, `PruneAudit`, `PruneWorkers`, `ClusterStats`, `ProvisionCatalogs`, `CleanupStores` and `BackfillRevisionUsers`. Each is scheduled per slot with idempotency key `"<task>:<slot>"`.
- **Store credentials** (`src/stores/credentials.rs`) are `pub(super)`:
  - trait `CredentialSource`;
  - `SecretReader`, which reads a Secrets Manager secret;
  - one lazily loaded `aws_config::defaults` chain shared with SES.
- **Catalog ids** come from the registry (`catalogs.id`, identity, never reused). `CatalogRow` (`src/store/catalogs.rs:1612`) carries `id`, `name`, `owner_team_id`, `member_access` and `store`. There is no catalog UUID.
- **Latest migrations:** `migrations/accounts/0053_catalogs_member_none.sql` and `migrations/catalog/0008_revisions_user_restore_aba.sql`.
- **Secret scan:** `okf::analysis::secrets::scan_secrets(path, text) -> Vec<Finding>` (`src/okf/analysis/secrets.rs:205`).
- **Search** is `SearchParams` / `SearchResult` (`src/mcp/search.rs:33`, `:64`): an in-memory snapshot scan, with `unavailable` for unreachable stores.
- **Test infrastructure.**
  - `just test` runs `scripts/test-pg.sh run scripts/test-redis.sh run ...` for `OKF_TEST_STORE` in `same` and `separate` (`justfile:32`).
  - `scripts/test-redis.sh` is the model for a shared per-run container with `up`, `down` and `run`.
  - `tests/support/stores.rs` has `create_catalog` and `StoreProxy`.
- **Existing dependencies:** `ring 0.17`, `sha2 0.11`, `base64 0.23`, `secrecy 0.10`, `tokio-util 0.7` (feature `io`), `aws-config`, `aws-sigv4`, `async-trait`, `chrono`, `url 2`, `tempfile 3`, `moka` and `futures-util 0.3` (feature `alloc`, which provides `BoxFuture` and `Stream`). There is no `aws-sdk-s3`, no `object_store`, no direct `uuid` and no sqlx `uuid` feature.
- **Config and CLI.** `max_import_bytes` is a top-level `Config` field (`src/config.rs:1012`). The `okf-mcp catalog ...` subcommands are `CatalogCommand` in `src/cli.rs:172`; there is no `src/cli/catalogs.rs`.
- **Tool reference.** Every tool's section in `docs/reference/tools.md` is generated by `src/mcp/reference.rs`. A task that adds a tool regenerates it with `OKF_UPDATE_TOOL_REFERENCE=1 cargo test --lib mcp::reference`.

## Decisions taken while planning (2026-12-01)

The spec is corrected for each in the commit that adds this plan (P6 and P7 in the commit answering review round 2).

- **P1 (corrects Decision 5): object keys use the registry's catalog id.** There is no catalog UUID. `catalogs.id` is allocated by the registry, unique across stores and never reused, so the key is `{prefix}/catalogs/{catalog id}/sha256/{hex digest}`. Temporary objects are `{prefix}/tmp/{upload uuid}`.

- **P2 (corrects the component table): `aws-sdk-s3`, not `object_store`.**
  - The SDK uses the same `aws-config` chain as SES and the store credentials: Pod Identity, the profile, and `AssumeRoleProvider` for `assume-role`. `object_store` would bring a second credential and HTTP stack.
  - Only the SDK lists and deletes object versions, which purge needs (Decision 22).
  - The SDK presigns natively, and works with MinIO, Garage and SeaweedFS through `endpoint_url` and `force_path_style`.
  - The filesystem backend is a small in-house `FilesystemStore` on `tokio::fs`. It uses write-to-temp-then-rename and has no presign.

- **P3 (new): `.files/` paths belong to attachment operations.**
  - A path whose directory ends in `.files` (an "attachment path") can be created, changed or deleted only by the attachment ops (Tasks 8-11, 14) and by `move_concept` / `delete_concept` (Task 11).
  - `edit_document`, `create_concept`, `replace_body` and the other write tools refuse such a path with `InvalidPath`. That stops anyone forging a manifest that names a digest they never uploaded.
  - A concept path inside a `.files/` directory is refused.
  - **The whole `.files/` subtree is reserved, not just valid attachment paths** (review of PR #1365, round 14). `okf::paths::in_files_tree(path)` is true when **any** ancestor segment ends in `.files`. In a ready catalog (P9), an ordinary op touching such a path is refused even when `AttachmentPath::parse` rejects it (for example `example.files/sub/notes.txt`). Attachment ops accept only valid direct-child paths, so a nested path can never be written by either.
  - An attachment path is valid only when its owning concept (`<dir>.md`) exists in the catalog or the changeset. This is checked when an edit is written (Task 7) and again against the merged workspace at publish, under the catalog lock (Task 9), so two changesets cannot together publish an orphan.
  - **`revert` is trusted for attachment paths** (review of PR #1365, round 3). It writes content taken verbatim from a stored revision of the same path in the same catalog, so it can restore a live manifest or a purged tombstone without reopening arbitrary manifest editing. Blobs live as long as any revision names them (Decision 7), and purge tombstones every revision, so a restored live manifest always has its bytes.

- **P4 (refines Decision 14): an intent row makes the upload crash-safe without listing the bucket.**
  - Before any bytes are written, `attachment_uploads (id uuid, catalog_id, changeset_id, created_at, sha256 NULL)` is inserted.
  - The handler then:
    1. streams to `tmp/{id}`;
    2. sets `sha256`;
    3. in one store transaction: takes `catalog_state` `FOR KEY SHARE` (refusing `CATALOG_GONE` if it is gone), then the digest lock (P6), then `SELECT .. FOR UPDATE` on its intent row (refusing if catalog cleanup already removed it, before any object is written); only then promotes `tmp/{id}` to the content key if it is absent, upserts `attachment_blobs` (`published_at` NULL), stages the manifest, and sets the intent's `finalized_at` (clearing `captured_text`) instead of deleting it. The content object is therefore only ever created while the intent row naming it is locked and the catalog row cannot be deleted, so either the blob row or the intent survives as its inventory;
    4. after commit: deletes **every version** of `tmp/{id}` (`delete_all_versions`; a plain `DeleteObject` in a versioned bucket only adds a delete marker and leaves the bytes), **then** deletes the finalized intent row. A failure is logged and leaves the row.
  - **A finalized intent is the inventory of its temporary copy** (review of PR #1365, round 23). Until every version of `tmp/{id}` is gone, the row keeps the catalog, the digest and the key, so nothing holds the bytes without a record. Housekeeping retries finalized intents every run, not after 24 hours: it deletes the tmp versions, then the row, and never touches the content key. Purge (Task 14) deletes, under the digest lock, the tmp versions of every intent in the catalog naming the digest (finalized or not), then those rows, so a purge leaves no temporary copy behind.
  - Housekeeping (Task 9) finishes or removes intents older than 24 hours, each under its digest lock:
    - it deletes every version of `tmp/{id}`;
    - it deletes every version of the content object only if no `attachment_blobs` row names the digest.

  > **Corrected (review of PR #1365, round 6).** Promotion moved from the preparation phase into step 3, under the catalog row lock, the digest lock and the intent's row lock. Catalog cleanup (Task 9) takes the same digest lock to delete an intent, and deletes `catalog_state` only after locking it `FOR UPDATE` and re-checking that no blob or intent row remains, so it can no longer delete the inventory while a promotion is about to recreate an object.

  > **Corrected (issue #1510).** A sweep pass no longer takes the oldest 500 candidates and stops: each kind pages by keyset and, once a candidate of a catalog fails, skips that catalog for the rest of the pass until 500 candidates were attempted or none are left (`Turn` in `src/attachments/sweep.rs`), so one bucket's outage cannot starve the others. The export's blob read is bounded by `ExportOptions::blob_timeout` (`[attachments].transfer_timeout`) and cancelled when the export future is dropped (`bounded_blob`, `src/store/export.rs`).

  > **Corrected (review of PR #1365, round 2).** Step 4 deletes every version of the temporary object, and step 3 re-checks the content object under the digest lock, so a concurrent sweep or purge can no longer leave a staged manifest without bytes.

- **P5 (refines Decision 20): staged bytes are swept by reference, not by age alone.** An `attachment_blobs` row with `published_at` NULL is removed, with its object and text, when it is older than 24 hours and no open changeset's entry manifest names its digest. `publish` sets `published_at` for each digest its manifests name, in its transaction, after re-checking the quota (spec Decision 21).

- **P6 (new, review of PR #1365 round 2): the digest lock guards every content object.** `attachments::lock_digest(tx, catalog_id, &Digest)` takes `pg_advisory_xact_lock(ATTACHMENT_LOCK_NAMESPACE, <first 4 bytes of the digest as i32 xor catalog id>)` on the catalog's store. A collision serialises two unrelated digests. **Multi-digest callers sort by lock key, not by digest** (review of PR #1365, round 15): the key mixes in the catalog id, so two catalogs on one store can map the same digest order to opposite key orders and deadlock. `attachments::lock_digests(tx, catalog_id, &[Digest])` computes every key, deduplicates and sorts the keys, and acquires them in that order; it is the only way to take more than one digest lock. Every path that deletes a content object, or relies on one existing, holds this lock, and does its object operation while holding it:
  - ingest step 3 (P4);
  - the sweep of unpublished blobs and stale intents (Task 9);
  - purge (Task 14);
  - catalog cleanup (Task 9).

  A deleter re-checks, under the lock, that no `attachment_blobs` row it is not deleting, and no younger unfinalized intent (a finalized one inventories only its tmp copy, P4), names the digest. It deletes the object, then the rows, and commits. An uploader of the same bytes waits for the lock, then sees the object missing and re-copies from its own `tmp/` object, which it deletes only after its commit. Holding a store connection during one S3 call is bounded by the S3 client's operation timeout (Task 5, 30 seconds) and waits on no pool, so it adds no wait cycle (catalog stores Task 11's acquisition-order rule).

  - **One lock order for staging and purge** (review of PR #1365, round 10). Every transaction that takes a digest lock takes it before any changeset entry, document or revision row lock, and never locks a `changesets` row after it:
    - staging (`write::apply_staged`): `catalog_state` `FOR KEY SHARE` (`lock_catalog`), the `changesets` row (`changesets::lock`), then the `StoreHook` with its digest locks, **then** the entry upserts. The hook therefore runs before `upsert_entry` (`src/write.rs:285`), not after it;
    - purge: the catalog advisory lock, the digest lock, then the document, revision and entry rows. It rewrites entry content only, never a `changesets` row (no `updated_at` bump), so it never waits on a changeset lock a stager holds. Its generation bump updates a non-key column of `catalog_state` (`FOR NO KEY UPDATE`), which does not conflict with a stager's `FOR KEY SHARE`;
    - publish: the catalog advisory lock and the changeset, then digest checks (Task 9) before it writes documents and revisions.
    So a stager waiting for a digest lock holds no row the purge needs, and the purge never needs the stager's changeset row: no cycle exists.

- **P7 (new, review of PR #1365 round 2): a referenced bucket's location is immutable.** `backend`, `bucket`, `prefix` and `root` cannot change while any catalog or store names the row: that would silently move every catalog's bytes out from under its inventory, the move v1 does not support. `endpoint`, `public_endpoint`, `region`, `force_path_style`, `download` and `credential` can change: they reach the same bytes differently. The same rule applies to startup's upsert of `default` from config: a location change to a referenced `default` refuses startup, naming the fields.

- **P8 (new, review of PR #1365 round 4): crashed uploads are reclaimed per bucket by prefix.** A crashed process cannot abort its multipart upload, and incomplete parts are neither object versions nor visible to an object listing. Rather than recording upload ids durably, every bucket's `tmp/` prefix is swept by age (`AttachmentStore::sweep_tmp`): object versions, delete markers and incomplete multipart uploads started more than 24 hours ago. Uploads last at most `transfer_timeout` (5 minutes), so nothing live is that old. The filesystem backend ages a file by its modification time, so the sweep age bounds how long an upload may stall (an older `put-*` staging file is removed under its upload, which then fails at `rename`): Task 9 passes 24 hours, and any other caller must choose an age well above `transfer_timeout`. An operator may also add an `AbortIncompleteMultipartUpload` lifecycle rule; the docs recommend it but nothing relies on it.

- **P9 (new, review of PR #1365 rounds 11 and 12): catalogs that already hold `.files/` paths are never reinterpreted.** Today nothing reserves the namespace (`src/okf/paths.rs`), so a catalog may already hold an ordinary file such as `example.files/notes.txt`, or even a concept inside such a folder.
  - Catalog migration 0009 adds `catalog_state.attachments_ready_at timestamptz NULL`. NULL means not ready. Every existing catalog starts NULL, so the migration reads no paths.
  - **Classification depends on readiness alone**, not on whether attachments are enabled. In a ready catalog, `.files/` paths are attachments (`DocKind::Attachment`), P3's guard applies and the owning-concept rule holds, even while attachments are disabled, because a ready catalog never accepts an ordinary write to a `.files/` path. In a catalog that is not ready, every path behaves exactly as today. On a server that has never enabled attachments, no catalog is ready, so behaviour is unchanged.
  - **Becoming ready** happens only while attachments are enabled, in its own short store transaction (`attachments::readiness::try_mark_ready`, implemented in Task 7): the catalog advisory lock, then `SELECT .. FROM catalog_state .. FOR UPDATE`, which conflicts with the `FOR KEY SHARE` every stager holds (`src/write.rs:201`), so it waits for in-flight writes to commit and blocks new ones until it ends (review of PR #1365, round 13). It takes no other lock, so it cannot join a cycle; publish therefore runs it after its own commit, never inside its transaction, which holds changeset rows a stager may be waiting for. It requires that no current document and no open changeset entry has a path under a `.files/` folder, and then sets `attachments_ready_at = now`. Three things trigger the check: a catalog created while attachments are enabled (ready at creation, Task 7), every publish (after commit, Task 9), and the first attachment tool call in that catalog (before staging, Task 8).
  - **Staging reads readiness fresh.** `write::apply_staged` re-reads `attachments_ready_at` from the `catalog_state` row it has just locked `FOR KEY SHARE` and classifies the op's paths with that value, never with the snapshot's cached one. Either the transition commits first and the stager sees it ready (P3's guard refuses the ordinary write), or the stager commits first and the transition then sees its `.files/` entry and stays not ready. A catalog never becomes un-ready, so disabling the feature later cannot let ordinary `.files/` content in.
  - **Legacy revisions are told apart by an explicit marker, not by time** (review of PR #1365, round 18; wall-clock order is unreliable because `now()` is the transaction's start, not its lock time). Migration 0009 adds `attachment_manifest boolean NOT NULL DEFAULT false` to `changeset_entries` and `revisions`. It is set true only when the content is a manifest written with attachment authority:
    - an entry staged by an `AttachmentAuthority::Attachment` op (attach, inline, move, delete carry, `move_attachment`);
    - an entry staged by `HistoryRevert` from a revision whose flag is true;
    - a revision published from a flagged entry, or written by import's attachment rules (Task 13);
    - purge's tombstone rewrites keep the flag.

    Every revision that existed before, or that was written while the catalog was not ready, is false. `HistoryRevert` (P3, Task 7) restores a `.files/` path only from a revision whose flag is true, so a legacy revision is refused, naming it, whatever its timestamp. `attachments_ready_at` serves only as a set-or-NULL readiness flag; no rule compares times.
  - In a catalog that is not ready, `attach`, `attach_inline`, `get_attachment` and `move_attachment` first run the readiness check. If it fails, they refuse with `OkfError::Refused` (not the bucket outage's `AttachmentsUnavailable`), naming the conflicting paths and saying to move them out of the `.files/` folders.
  - Import applies Task 13's attachment rules only when the target catalog is ready; otherwise it keeps today's rules for every path. **Import decides that inside its transaction, not before** (review of PR #1365, round 22): it bypasses `write::apply_staged`, so it takes `catalog_state` `FOR KEY SHARE` (conflicting with `try_mark_ready`'s `FOR UPDATE`) and re-reads `attachments_ready_at` there. If the value differs from the one its preparation assumed, it rolls back and returns `Conflict` ("the catalog's attachment mode changed during the import; run it again"), leaving its intents for the sweep. While import holds that row lock, `try_mark_ready` waits; once the import commits, the transition sees any ordinary `.files/` document it wrote and leaves the catalog not ready.
  - Nothing is converted automatically, and no content is ever read as a manifest outside a ready catalog.

## Shared types and schema

```rust
// src/attachments/mod.rs
pub mod buckets;   // types: Task 1; registry: Task 6
pub mod ingest;    // Task 8
pub mod manifest;  // Task 1
pub mod purge;     // Tasks 14-15
pub mod readiness; // Task 7
pub mod store;     // Tasks 4-5
pub mod sweep;     // Task 9
pub mod token;     // Task 2

// src/attachments/manifest.rs (Task 1)
/// A validated attachment filename: one NFC path segment, 1-255 bytes, no control chars,
/// no `/` or `\`, not `.` or `..`.
pub struct AttachmentName(String);
/// A lowercase hex SHA-256.
pub struct Digest([u8; 32]);
/// `<concept stem>.files/<name>` and its owning concept `<concept stem>.md`.
pub struct AttachmentPath { concept: String, name: AttachmentName }
impl AttachmentPath {
    pub fn new(concept_path: &str, name: AttachmentName) -> Result<Self, OkfError>;
    /// `Some` when `path` is an attachment path (P3).
    pub fn parse(path: &str) -> Option<Self>;
    pub fn path(&self) -> String;
    pub fn concept(&self) -> &str;
}
#[serde(untagged)]
pub enum Manifest {
    /// `incarnation` names the `attachment_blobs` row the bytes were staged against;
    /// a purge ends it, and a later upload of the same bytes starts a new one.
    Live { sha256: Digest, size: u64, media_type: String, uploaded_by: String, incarnation: Uuid },
    /// `purged` must be `true` (checked on deserialize).
    Purged { purged: bool, sha256: Digest, size: u64, media_type: String },
}

// src/attachments/store.rs (Task 4)
#[async_trait]
pub trait AttachmentStore: Send + Sync + std::fmt::Debug {
    /// Streams `body` to `key`, at most `max` bytes; returns the SHA-256 and size.
    async fn put_stream(&self, key: &ObjectKey, body: BodyStream, max: u64)
        -> Result<(Digest, u64), AttachmentError>;
    /// Copies `from` to `to` unless `to` exists. Leaves `from`: the caller deletes it after
    /// its commit, with `delete_all_versions` (P4).
    async fn promote(&self, from: &ObjectKey, to: &ObjectKey) -> Result<(), AttachmentError>;
    async fn head(&self, key: &ObjectKey) -> Result<Option<u64>, AttachmentError>;
    async fn get_stream(&self, key: &ObjectKey) -> Result<BodyStream, AttachmentError>;
    /// Deletes every version of `key` (versioned buckets) or the object.
    async fn delete_all_versions(&self, key: &ObjectKey) -> Result<(), AttachmentError>;
    /// `None` for a backend that cannot presign (filesystem).
    async fn presign_get(&self, key: &ObjectKey, ttl: Duration, disposition: &str)
        -> Result<Option<Url>, AttachmentError>;
    /// Removes everything under `{prefix}/tmp/` started before `older_than`: every
    /// object version and delete marker, and (S3) every incomplete multipart
    /// upload, via `ListMultipartUploads` + `AbortMultipartUpload`. The only
    /// recovery a crashed upload needs (P8).
    async fn sweep_tmp(&self, older_than: DateTime<Utc>) -> Result<TmpSweep, AttachmentError>;
}
pub type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;
/// What one `sweep_tmp` call removed, for the housekeeping log line.
pub struct TmpSweep { pub versions_deleted: u64, pub uploads_aborted: u64 }
/// A backend failure. Neither `Display` nor `Debug` ever carries a credential,
/// a presigned URL or object bytes: `Unavailable`'s text is built from the
/// error's kind and service code only (Task 5 mirrors `CredentialError`).
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    /// The body passed `put_stream`'s `max`.
    #[error("object exceeds {max} bytes")]
    TooLarge { max: u64 },
    /// `get_stream` found no object at the key.
    #[error("object not found")]
    NotFound,
    /// Network, credentials, timeout or I/O.
    #[error("object store unavailable: {0}")]
    Unavailable(String),
}
impl AttachmentError {
    /// `TooLarge` maps to `OkfError::AttachmentTooLarge`; `NotFound` and
    /// `Unavailable` map to `OkfError::AttachmentsUnavailable { bucket }`, logging
    /// the detail at WARN with the bucket's name. A caller that treats a
    /// missing object differently (Task 10's 404) matches `NotFound` first.
    pub fn into_okf(self, bucket: &BucketName) -> OkfError;
}

// src/attachments/buckets.rs (types: Task 1, needed by Task 1's config and
// error and by Task 5's S3 client; the `Buckets` registry: Task 6)
pub struct BucketName(String);          // like StoreName: [a-z0-9-], <= 63
pub enum BucketBackend { S3, Filesystem }
pub enum DownloadMode { Presign, Proxy }
/// One `buckets` row. `[attachments.default_bucket]` deserializes into it with
/// `name` fixed to `default`. `validate` enforces `buckets_backend_shape`.
pub struct BucketRow {
    pub name: BucketName,
    pub backend: BucketBackend,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub endpoint: Option<Url>,
    pub public_endpoint: Option<Url>,
    pub force_path_style: bool,
    pub root: Option<PathBuf>,
    pub download: DownloadMode,
    pub prefix: String,
    pub credential: String,
}
pub struct Buckets { /* rows cached, one client per bucket, built on first use */ }
impl Buckets {
    pub async fn get(&self, bucket: &BucketName) -> Result<Arc<dyn AttachmentStore>, OkfError>;
    pub async fn row(&self, bucket: &BucketName) -> Result<BucketRow, OkfError>;
    pub async fn forget(&self, bucket: &BucketName);
    // Added by Task 6: `Buckets::new(accounts, aws)`, `probe(&BucketRow)` (the
    // reachability check), `forget_all()`. Reach it as `app.buckets()`.
}

// src/attachments/ingest.rs (Task 8, all three sources)
pub enum Source {
    /// The upload route's body and the grant's cap.
    Stream(BodyStream, u64),
    /// `attach_inline`'s decoded bytes, at most `inline_max`.
    Bytes(Bytes),
    /// Import's spooled archive entry (Task 13) and its length.
    File(std::fs::File, u64),
}
/// One prepared file. Its captured text is on the intent row, not here.
pub struct Prepared {
    pub intent: Uuid, pub sha256: Digest, pub size: u64,
    pub has_text: bool, pub media_type_sniffed: String,
}
/// One finalized file: the incarnation the manifest must carry.
pub struct Finalized { pub sha256: Digest, pub size: u64, pub incarnation: Uuid }

// src/attachments/purge.rs (Task 14; Task 15 adds `receipt`)
pub struct PurgeArgs<'a> { pub actor: &'a AuditActor, pub reason: Option<&'a str>, pub owner: Option<&'a str> }
pub struct PurgedPath { pub path: String, pub revisions: Vec<i32> /* first 100 */, pub revision_count: u64 }
pub struct PurgeReport { pub catalog: String, pub paths: Vec<PurgedPath> /* first 1000 */, pub rewritten: u64, pub truncated: bool }
// > **Corrected (issue #1382, 2026-12-02).** `actor` is the `AuditActor` the audit entry needs, not a
// > string; `owner` is `Some(users.id)` for the owner tool (checked under the owner membership lock inside
// > the purge) and `None` for Task 15's admin purge; `paths` is a bounded `Vec<PurgedPath>` (capped at 1000 paths with 100 revisions each, plus exact `revision_count`, `rewritten` and `truncated`, because a history is unbounded; serialized, with a
// > JSON schema, so the tool can return it). `purge_in_catalog` is `pub async fn(app, &CatalogRow,
// > &Digest, &PurgeArgs) -> Result<PurgeReport, OkfError>`; `commit_purge` is its crate-private
// > commit-without-refresh half.

// src/error.rs (Task 1): new OkfError variants
AttachmentTooLarge { max: u64 }                   // 413
AttachmentQuotaExceeded { used: u64, quota: u64 } // 413, MCP error names both
AttachmentPurged { path: String }                 // 410
AttachmentsUnavailable { bucket: BucketName }     // 503; logs the bucket on the local side
// Disabled attachments need no variant: the tools are removed and the routes not mounted.
```

Migrations (Task 3):

```sql
-- migrations/accounts/0054_attachment_buckets.sql
CREATE TABLE buckets (
    name             text PRIMARY KEY CHECK (name ~ '^[a-z0-9-]{1,63}$'),
    backend          text NOT NULL CHECK (backend IN ('s3', 'filesystem')),
    bucket           text,
    region           text,
    endpoint         text,
    public_endpoint  text,
    force_path_style boolean NOT NULL DEFAULT false,
    root             text,
    download         text NOT NULL CHECK (download IN ('presign', 'proxy')),
    prefix           text NOT NULL DEFAULT '',
    credential       text NOT NULL DEFAULT 'default-chain',
    created_at       timestamptz NOT NULL,
    updated_at       timestamptz NOT NULL,
    CONSTRAINT buckets_backend_shape CHECK (CASE backend
        WHEN 's3' THEN bucket IS NOT NULL AND root IS NULL
        ELSE root IS NOT NULL AND bucket IS NULL AND download = 'proxy' END)
);
ALTER TABLE stores ADD COLUMN bucket text;
ALTER TABLE stores ADD CONSTRAINT stores_bucket_fkey
    FOREIGN KEY (bucket) REFERENCES buckets (name) NOT VALID;
-- migrations/accounts/0055_attachment_catalogs.sql (catalogs alone in its file, as 0037)
ALTER TABLE catalogs ADD COLUMN bucket text NOT NULL DEFAULT 'default';
ALTER TABLE catalogs ADD COLUMN attachment_quota bigint;
ALTER TABLE catalogs ADD CONSTRAINT catalogs_attachment_quota_check
    CHECK (attachment_quota >= 0) NOT VALID;
-- No FK from catalogs.bucket: the `default` row is seeded at startup (Task 6),
-- after migrations; startup refuses to serve if any catalogs.bucket names no row.

-- migrations/accounts/0056_attachment_audit.sql (alone in its file, as 0038)
-- target_kind gains 'bucket' (target_name = the bucket's name), NOT VALID.
-- migrations/accounts/0057_attachment_validate.sql: VALIDATE both audit checks, stores_bucket_fkey
-- and catalogs_attachment_quota_check, as 0039.

-- One table's exclusive lock per file, as accounts 0038 and 0055 (review of PR #1392, round 2):
-- migrations/catalog/0009_attachments_ready.sql
ALTER TABLE catalog.catalog_state ADD COLUMN attachments_ready_at timestamptz;
-- migrations/catalog/0010_attachments_entry_flag.sql
ALTER TABLE catalog.changeset_entries ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;
-- migrations/catalog/0011_attachments_revision_flag.sql
ALTER TABLE catalog.revisions ADD COLUMN attachment_manifest boolean NOT NULL DEFAULT false;
-- migrations/catalog/0012_attachments_kind.sql
ALTER TABLE catalog.documents DROP CONSTRAINT documents_kind_check;
ALTER TABLE catalog.documents ADD CONSTRAINT documents_kind_check
    CHECK (kind = ANY (ARRAY['concept','index','log','machinery','attachment'])) NOT VALID;
-- migrations/catalog/0013_attachment_tables.sql (attachment_uploads without the changeset FK)
CREATE TABLE catalog.attachment_blobs (
    catalog_id   bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    sha256       bytea NOT NULL CHECK (length(sha256) = 32),
    size         bigint NOT NULL CHECK (size >= 0),
    created_at   timestamptz NOT NULL,
    published_at timestamptz,
    -- New on insert, kept by the ingest upsert of an existing row; purge deletes the
    -- row, so re-uploaded bytes get a new value (review of PR #1365, round 24).
    incarnation  uuid NOT NULL,
    PRIMARY KEY (catalog_id, sha256)
);
CREATE INDEX attachment_blobs_unpublished ON catalog.attachment_blobs (created_at)
    WHERE published_at IS NULL;
CREATE TABLE catalog.attachment_text (
    catalog_id bigint NOT NULL,
    sha256     bytea NOT NULL,
    text       text NOT NULL,
    tsv        tsvector GENERATED ALWAYS AS (to_tsvector('simple', text)) STORED,
    PRIMARY KEY (catalog_id, sha256),
    FOREIGN KEY (catalog_id, sha256)
        REFERENCES catalog.attachment_blobs (catalog_id, sha256) ON DELETE CASCADE
);
CREATE INDEX attachment_text_tsv ON catalog.attachment_text USING gin (tsv);
CREATE TABLE catalog.attachment_uploads (
    id           uuid PRIMARY KEY,
    catalog_id   bigint NOT NULL REFERENCES catalog.catalog_state (id) ON DELETE CASCADE,
    changeset_id bigint,
    sha256       bytea,
    -- Captured text and the sniffed type, set with sha256 (P4 step 2), so a
    -- prepared file carries no text in memory until finalize moves it into
    -- attachment_text (review of PR #1365, round 8).
    captured_text text,
    media_type_sniffed text,
    -- Set by finalize; the row then only inventories tmp/{id} until its
    -- versions are deleted (P4 step 4, review of PR #1365 round 23).
    finalized_at timestamptz,
    created_at   timestamptz NOT NULL
);
CREATE INDEX attachment_uploads_created ON catalog.attachment_uploads (created_at);
-- Deleting a catalog cascades to its uploads; this index keeps that from scanning the table.
CREATE INDEX attachment_uploads_catalog ON catalog.attachment_uploads (catalog_id);
-- migrations/catalog/0014_attachment_uploads_changeset.sql
ALTER TABLE catalog.attachment_uploads ADD CONSTRAINT attachment_uploads_changeset_id_fkey
    FOREIGN KEY (changeset_id) REFERENCES catalog.changesets (id) ON DELETE SET NULL;
CREATE INDEX attachment_uploads_changeset ON catalog.attachment_uploads (changeset_id)
    WHERE changeset_id IS NOT NULL;
-- migrations/catalog/0015_attachments_validate.sql
ALTER TABLE catalog.documents VALIDATE CONSTRAINT documents_kind_check;
```

Config (Task 1, `src/config.rs`, `[attachments]`):
- `enabled` (bool, default false);
- `max_file_size` (ByteSize, 50MiB), `default_catalog_quota` (ByteSize, 1GiB), `inline_max` (ByteSize, 256KiB), `text_capture_max` (ByteSize, 1MiB);
- `max_concurrent_transfers` (u32, 16);
- `transfer_timeout` (humantime, 5m);
- `token_signing_key_file` (path, required when enabled);
- `[attachments.default_bucket]`: the `buckets` row's fields except `name`, read into `BucketRow`.

Validation: the default bucket's backend shape (`BucketRow::validate`, as the SQL check above), and `inline_max <= text_capture_max <= max_file_size`.

Config (Task 13, top level beside `max_import_bytes`): `import_spool_dir` (path, optional; default the OS temp dir), where import spools the request body and attachment entries.

Test fixtures (Task 7, `tests/support/attachments.rs`), so a task can test its own rule before the task that builds the real operation:
- `seed_manifest(pool, catalog, path, &Manifest)` publishes a manifest document and its revision with `attachment_manifest = true`, bypassing ingest. For `Live` it also inserts the published `attachment_blobs` row with the manifest's incarnation, and writes the object when a store is given.
- `drop_blob(pool, catalog, &Digest)` deletes the blob row (its text cascades), as a purge does, and touches no manifest or object.

The end-to-end version of each such test lives with the task that builds the real operation.

## Task dependencies

```
1 -> 2, 3, 4 (parallel)
4 -> 5
3, 5 -> 6
1, 6 -> 7
2, 7 -> 8
8 -> 9, 10, 11, 12 (parallel)
9, 10 -> 13
9, 10 -> 14 -> 15
10 -> 16
all -> 17 -> 18
```

Every task's prerequisites are listed, so each PR can pass the gates on its own (review of PR #1365, round 11): Task 6 needs Task 5's S3 client, Task 8 mints Task 2's upload tokens, and Tasks 13 and 14 test Task 9's sweep and quota. A test that needs a later task's operation lives with that later task (corrected after PR #1365 merged: Tasks 7-10 and 12 had tests that needed `attach`, the sweep, downloads or purge before they existed).


---

### Task 1: manifest, path rules, errors and config

**Files:** create `src/attachments/mod.rs`, `src/attachments/manifest.rs`, `src/attachments/buckets.rs` (types only); modify `Cargo.toml` (`uuid`, sqlx's `uuid` feature, `unicode-normalization`), `src/lib.rs`, `src/error.rs`, `src/config.rs`, `docs/superpowers/specs/2026-12-01-okf-attachments-design.md` (only if anything here differs).

- [ ] Add the dependencies above, commented in `Cargo.toml` as the others are.
- [ ] `BucketName`, `BucketBackend`, `DownloadMode` and `BucketRow` (shared types above): `BucketName::new` follows `StoreName`'s rules, and `BucketRow::validate` enforces the backend shape (S3 has `bucket` and no `root`; filesystem has `root`, no `bucket`, and `download = proxy`).
- [ ] `AttachmentName::new`:
  - NFC-normalize with `unicode-normalization`;
  - refuse empty, more than 255 bytes, control characters, `/`, `\`, `.`, `..`, a trailing `.md` (so an attachment is never mistaken for a concept), and a trailing `.purged.json` (reserved for exported tombstones, Task 13; review of PR #1365);
  - also apply the existing path rules (`okf::paths::normpath` must leave it unchanged).
- [ ] `AttachmentPath::new(concept_path, name)` requires `concept_path` to be a concept path (`paths::is_concept`). `AttachmentPath::parse(path)` returns `Some` exactly when the parent directory's basename ends in `.files` and the stem is non-empty.
- [ ] `Manifest` serde round-trips, rejects unknown fields, and serializes with sorted keys and no whitespace (stable bytes, so equal manifests diff as equal). `Digest` serializes as 64 lowercase hex characters.
- [ ] Add the `OkfError` variants above, with HTTP statuses and MCP error mapping in the existing `OkfError` conversions.
- [ ] Add `AttachmentsConfig` to `Config` with the keys and validation above.
  > **Corrected (issue #1369, 2026-12-01).** Shipped in `src/config.rs`: `Config::attachments` is an `AttachmentsConfig` (not an `Option`), so later tasks test `config.attachments.enabled`; `default_bucket` and `token_signing_key_file` are `Option`s that `validate` requires when `enabled`. `BucketRow` is `Deserialize` with `name` defaulting to `default` (validation refuses another name for `[attachments.default_bucket]`), `download` defaulting to `presign` (so a filesystem bucket must say `download = "proxy"`) and `credential` to `default-chain`. `BucketName::new` and `StoreName::parse` share `stores::is_name_slug`; `BucketRow::validate` returns `OkfError::Refused`. `AttachmentName::new` refuses with `OkfError::InvalidPath`. `Digest` has `parse`, `from_bytes` and `as_bytes`, and `Manifest` has `to_bytes` and `from_bytes`. `AttachmentsUnavailable` is built with `OkfError::attachments_unavailable(&bucket)`, which logs the bucket on the local side. `AttachmentPath::parse` is stricter than "parent ends in `.files`": it also requires a valid `AttachmentName` as the last segment and a valid owning concept path, so `a.files/b.md` and `index.files/x` give `None`.
- [ ] Tests:
  - `attachment_names_follow_the_rules` (a hegel property: every accepted name round-trips through `AttachmentPath::parse(path())`);
  - `md_dot_and_tombstone_suffix_names_are_refused`;
  - `parse_recognizes_only_files_directories`;
  - `manifest_bytes_are_stable`;
  - `purged_manifest_round_trips`;
  - `config_defaults_and_bounds`;
  - `filesystem_default_bucket_must_proxy`;
  - `bucket_names_follow_store_name_rules`;
  - `uuid_columns_round_trip_through_sqlx` (proves the sqlx feature is on).

### Task 2: signed tokens

**Files:** create `src/attachments/token.rs`.

- [ ] Port the signed-token design described in the spec, Decision 12.
  - Format: `base64url(claims || tag)`. `claims` is compact JSON with `purpose` (`upload` | `download`), the grant fields and `exp` (Unix seconds). `tag` is HMAC-SHA256 through `ring::hmac`.
  - Claims are parsed only after the tag verifies.
  - Lifetimes: `UPLOAD_LIFETIME` is 10 minutes, `DOWNLOAD_LIFETIME` 5 minutes.
- [ ] `SigningKey::load(path)` reads the file into a `SecretSlice<u8>` and refuses fewer than 32 bytes, naming the config key and suggesting `openssl rand 32`.
- [ ] API:
  - `mint(&Grant, now)`;
  - `verify_upload(token, now) -> Result<UploadGrant, TokenRejected>`;
  - `verify_download(token, now) -> Result<DownloadGrant, TokenRejected>`.
- [ ] Grants:
  - `UploadGrant { user: String, catalog_id: i64, changeset_id: i64, concept: String, name: AttachmentName, max: u64, media_type: Option<String> }`: `media_type` is the type declared to `attach`, signed into the token so the stateless PUT can recover it (review of PR #1365, round 6). The generated curl command needs no `Content-Type`; a request header is ignored;
  - `DownloadGrant { user: String, catalog_id: i64, sha256: Digest, incarnation: Uuid, name: AttachmentName, media_type: String }`: proxy redemption (Task 10) answers 410 unless the digest's `attachment_blobs` row still has that `incarnation`, so a token minted before a purge never serves bytes uploaded again afterwards (review of PR #1365, round 27). Presigned S3 URLs keep their documented 5-minute window.
- [ ] Failure handling: every failure is one `TokenRejected`. The reason is logged at DEBUG, never the token.
- [ ] Tests (hegel):
  - `tokens_round_trip_before_expiry` (including `media_type` `Some` and `None`);
  - `any_byte_change_is_rejected`;
  - `rejected_from_expiry_on`;
  - `wrong_purpose_is_rejected`;
  - `foreign_key_is_rejected`;
  - `short_keys_are_refused`;
  - `rejection_never_logs_the_token` (assert only that the token is absent from the captured logs; matching a redacted form would tie the test to the log format).

> **Corrected (issue #1370, 2026-12-01).** Shipped in `src/attachments/token.rs`:
> - `UPLOAD_LIFETIME` and `DOWNLOAD_LIFETIME` are `std::time::Duration` constants (Task 10 passes `DOWNLOAD_LIFETIME` to `presign_get` as is).
> - `mint`, `verify_upload` and `verify_download` are methods on `SigningKey`, and `now` is Unix seconds as `u64`.
> - `Grant` is an enum, `Grant::Upload(UploadGrant)` or `Grant::Download(DownloadGrant)`.
> - `SigningKey::load(&Path)` returns `OkfError::Io` for an unreadable file and `OkfError::Refused` for fewer than 32 bytes; `SigningKey::from_bytes(SecretSlice<u8>)` does the length check, so tests need no file.
> - `TokenRejected` is a unit struct with no payload.
> - A token is invalid from `exp` on (`now >= exp`), where `exp` is `now + lifetime` at mint.

### Task 3: migrations

**Files:** create the eleven migration files above (accounts 0054 to 0057; catalog 0009 to 0015); modify `src/store/documents.rs` (`kind_name`), `src/okf/snapshot.rs` (`DocKind::Attachment`), `src/store/audit.rs`.

- [ ] Add the SQL above, split as it shows, with `0015` validating `documents_kind_check` in the catalog folder.
- [ ] `DocKind::Attachment` is decided by `AttachmentPath::parse(path).is_some()`, ahead of the markdown checks, **only when the catalog's `attachments_ready_at` is set** (P9); otherwise the kind is decided as today. `kind_name` maps it to `"attachment"`.
- [ ] Migrations 0009 to 0011 add `catalog_state.attachments_ready_at` (NULL for every existing catalog) and `attachment_manifest boolean NOT NULL DEFAULT false` on `changeset_entries` and `revisions` (P9).
- [ ] Tests (P9, migration and classification only; later tests live with the task that supplies their last prerequisite):
  - `existing_catalogs_are_not_ready_after_migration`;
  - `classification_follows_attachments_ready_at` (the same `.files/` path is an attachment with the column set, an ordinary document without it);
  - `with_attachments_never_enabled_no_path_is_classified`.
  - Check every `match` on `DocKind`; the compiler lists them. In `src/http/api/browse.rs:236`, attachments get `"attachment"`.
  - Lint, sprawl, search and links skip `Attachment` documents as they skip non-markdown files. Add a test per analysis.
- [ ] New audit actions:
  - account: `bucket.added`, `bucket.changed`, `bucket.removed` (target kind `bucket`), `store.bucket_changed` (target `store`), `catalog.quota_changed`, `attachment.admin_purged` (target `catalog`);
  - catalog store: `catalog.attachment_purged`.
- [ ] Tests:
  - `catalog_migration_adds_attachment_tables` (both test modes);
  - `existing_catalogs_get_the_default_bucket`;
  - `an_attachment_path_is_derived_as_attachment`;
  - `analyses_skip_attachment_documents`;
  - `bucket_target_kind_is_accepted`.

> **Corrected (issue #1371, 2026-12-01).** Shipped differently from the text above:
> - **Classification API.** `DocKind::attachment(path, attachments_ready) -> Option<DocKind>` (`src/okf/snapshot.rs`) is the one rule: `Some(Attachment)` only when the flag is true and `AttachmentPath::parse` accepts the path. `Derived::of_path(path, doc, attachments_ready)` (`src/store/documents.rs`) wraps it for the stored columns and falls back to `Derived::of(doc)`. `DocKind::of` is unchanged and still markdown-only.
> - **Callers are not switched yet.** `Derived::of(snapshot.get(path))` is still what `store/publish.rs` (writing documents), `store/import.rs`, `store/catalogs.rs` (starter files) and `store/repair.rs` call. No catalog is ready until Task 7, so nothing changes for them. **Task 7 (the fresh readiness read), Task 9 (publish) and Task 13 (import) must switch their call to `Derived::of_path` with the readiness they read under their lock.**
>
> > **Corrected (issue #1375, 2026-12-01).** Task 7 switched `store/catalogs.rs` (starter files) to `Derived::of_path` with the creation-time readiness. `store/repair.rs` writes only index files and stays on `Derived::of`. **Tasks 9 and 13 still must switch theirs.**
> - **A `Snapshot` never holds an attachment.** It lists markdown files only (`list_markdown`) and attachment names cannot end in `.md`, so `DocKind::Attachment` exists for `documents.kind` and for matches over `DocKind`. `SnapshotDoc::in_link_graph` is false for it, so links, backlinks and index drift skip one, and every other analysis already filters by `Concept`. `analyses_skip_attachment_documents` (`src/okf/analysis/attachment_tests.rs`) re-labels a markdown file with the test-only `Snapshot::recast_as_attachment`.
> - **Audit.** The seven actions are in `src/store/audit.rs`, with `Target::Bucket(name)`. `catalog.attachment_purged` is added to `Action::is_catalog_event`, so it is recorded on the catalog's store with `record_catalog` (the six catalog events became seven); the other six are account-database actions. `docs/operations.md` still says "the six catalog events": **Task 17 must say seven and list `catalog.attachment_purged`, and document the new actions.**
> - **Where the tests are.** `existing_catalogs_get_the_default_bucket` and `bucket_target_kind_is_accepted` are in `src/db.rs` (account migrations). The catalog-migration and classification tests are in `src/store/attachment_migration_tests.rs`. The test helper `undo_adoption` in `src/db.rs` also undoes 0009, as it does 0003, 0005 and 0006.
> - **Constraints on existing tables are NOT VALID** (review of PR #1392, round 1). An inline CHECK or REFERENCES on a new column of `stores` or `catalogs` is validated under the lock of the ADD, so 0054 adds `stores_bucket_fkey` and 0055 adds `catalogs_attachment_quota_check`, both NOT VALID, and 0057 validates them with the audit checks. Constraints on the new catalog tables need nothing: the tables are empty.
> - **Migration numbers** were checked against the base: accounts 0054 to 0057 are the next free numbers; the accounts file 0054 was split in review round 3 of PR #1392 so `catalogs` is locked alone (0054 buckets and `stores`, 0055 `catalogs`, 0056 the audit widen, 0057 validation), and Task 17's `0057_attachment_admin_purges.sql` is now `0058_attachment_admin_purges.sql`. Catalog 0009 and 0010 became seven files, 0009 to 0015 (review of PR #1392, round 2: one existing table's exclusive lock per file; `attachment_uploads` gains indexes on `catalog_id` and, partial, on `changeset_id`). Task 17's `0011_attachment_purge_receipts.sql` is now `0016_attachment_purge_receipts.sql`.

### Task 4: `AttachmentStore`, the memory fake and the filesystem backend

**Files:** create `src/attachments/store.rs`, `src/attachments/store/memory.rs`, `src/attachments/store/filesystem.rs`, `src/attachments/store/conformance.rs`.

- [ ] The trait, `BodyStream`, `TmpSweep` and `AttachmentError` (shared types above), with `AttachmentError::into_okf` and a test that no variant's `Display` or `Debug` holds more than its fields.
- [ ] `ObjectKey`:
  - built only by `ObjectKey::blob(prefix, catalog_id, &Digest)` and `ObjectKey::tmp(prefix, Uuid)` (P1);
  - never built from user input;
  - `Display` gives the key.
- [ ] `put_stream`:
  - hashes with `sha2::Sha256` as it writes;
  - fails with `AttachmentTooLarge` as soon as `max` is passed, leaving no object behind (the filesystem backend removes its partial file; the S3 backend in Task 5 aborts its multipart upload).
- [ ] `MemoryStore`:
  - a `RwLock<HashMap<String, Vec<Bytes>>>`, where a list per key models versions;
  - `presign_get` returns `https://memory.example.com/<key>?sig=test` so tests can tell the modes apart;
  - a `fail_next(n)` switch for outage tests;
  - not behind `#[cfg(test)]`, so integration tests can use it.
- [ ] `FilesystemStore { root }`:
  - writes to `root/tmp/` and renames, creating parent directories;
  - **every final key is installed atomically, `promote` included** (review of PR #1365, round 20), so a crashed process never leaves a partial content object that a later upload would accept as present:
    - `promote` checks for the target first (under the digest lock, P6, so no other installer races it) and keeps an existing one: the existing-target contract;
    - otherwise it copies the source into a fresh `root/tmp/promote-<uuid>`, calls `sync_all`, and `std::fs::rename`s it onto the target. `rename` is atomic within one filesystem, and needs no hard-link support (review of PR #1365, round 21: a hard-link-only fallback would fail exactly where hard links do). A crash leaves at most a temp file under `tmp/`, which `sweep_tmp` (P8) reclaims, never a partial target;
    - the root must be one filesystem: construction refuses a root whose `tmp/` and content tree report different devices (`std::os::unix::fs::MetadataExt::dev`), so the rename can never fail with `EXDEV`. The docs (Task 17) say not to mount anything below the root;
    - it then `sync_all`s the target's parent directory;
    - it leaves the source in place; the caller deletes the source after its commit (P4 step 4);
    - S3's `CopyObject` is atomic by itself (Task 5);
  - `presign_get` returns `None`;
  - refuses at construction a root that isn't an existing writable directory.
- [ ] Shared conformance suite in `src/attachments/store/conformance.rs`: a macro instantiated for both backends here (and S3 in Task 5) covering:
  - `put_then_get_round_trips`;
  - `put_over_max_leaves_nothing`;
  - `promote_is_idempotent`;
  - `promote_keeps_an_existing_target`;
  - `promote_leaves_the_source`;
  - `an_interrupted_promote_copy_never_leaves_a_partial_target` (filesystem: a fault hook after half the bytes are copied to the temp file leaves the target absent; a retry promotes the full bytes, and their digest matches);
  - `filesystem_store_refuses_a_root_spanning_two_devices` (unit test over the device check, with the devices supplied by a test seam);
  - `delete_all_versions_removes_every_version`;
  - `head_of_missing_is_none`.

> **Corrected (issue #1372, 2026-12-01).** Shipped in `src/attachments/store.rs` and `src/attachments/store/`:
> - `ObjectKey` also has `tmp_prefix(prefix)` (`{prefix}/tmp/`), and an empty or slash-wrapped prefix is allowed. `BodyHasher` (count, hash and cap one body) and `body_from_bytes` / `body_from_chunks` are shared by the backends; Task 5's `put_stream` reuses `BodyHasher`. `AttachmentError::from_io` builds `Unavailable` from an I/O error's kind only.
> - `MemoryStore::new(prefix)` (not a unit struct): `sweep_tmp` needs the prefix. Versions are `Vec<Version { bytes, created }>`, not `Vec<Bytes>`, because `sweep_tmp` needs their age. `fail_next(n)` fails the next `n` calls of any method.
> - `FilesystemStore::new(root, prefix)` is synchronous (a few syscalls at bucket-client build; Task 6 calls it from `spawn_blocking`). The staging directory is `root/tmp/`, always, beside the content tree; upload objects are `root/{prefix}/tmp/<uuid>`, and `sweep_tmp` reclaims both directories (once, when the prefix is empty). Construction also refuses a prefix that is not a plain relative path.
> - Review rounds 1 and 2: construction probes writability of `root`, `root/tmp` and `root/{prefix}` (not just `tmp/`) and refuses when any of the three is on another device than the root; an install `fsync`s every directory it created, up to and including the first that already existed, not only the parent. The module is Unix-only (`compile_error!` elsewhere).
> - Final review round: a `put_stream` whose install fails after the rename (a directory sync) removes the object it just installed, best effort, so a failed put leaves nothing; a failed `promote` never removes its target (it may be shared content) and may leave it, which a retry accepts as `Ok`.
> - The suite is `attachment_store_conformance!(<expr>)` (`#[macro_export]`, so `crate::attachment_store_conformance!` from any module). The expression is an `async` block (or any future) that yields a `conformance::Fixture` (`Fixture::new(store, prefix)`, `.keeping(guard)` to hold a temp dir or container). The tests land in a `conformance` module of the caller, whose `use super::*` scope the expression sees. Task 5 instantiates it for S3 the same way. It adds `a_failing_body_leaves_nothing`, `promote_of_a_missing_source_is_not_found`, `get_of_missing_is_not_found` and `sweep_tmp_reclaims_only_old_tmp_objects`. The backend-specific tests (`an_interrupted_promote_copy_never_leaves_a_partial_target`, `filesystem_store_refuses_a_root_spanning_two_devices`) live in `filesystem.rs`: the macro covers only what every backend does.

### Task 5: the S3 backend and credentials

**Files:** create `src/attachments/store/s3.rs`, `src/attachments/credentials.rs`, `scripts/test-s3.sh`; modify `Cargo.toml`, `justfile`, `src/stores/credentials.rs` (visibility only).

- [ ] Add `aws-sdk-s3` with `default-features = false, features = ["rt-tokio", "default-https-client"]`, matching SES. Comment it in `Cargo.toml` as the other AWS crates are.
- [ ] `S3Store` from a `BucketRow` (Task 1):
  - `endpoint_url` from `endpoint`;
  - `force_path_style`;
  - region;
  - a second client for presigning when `public_endpoint` is set, so presigned URLs carry the public host.
- [ ] Operations:
  - `put_stream`: multipart upload with 8 MiB parts (one `PutObject` when the body ends inside the first part), aborting on any error, overflow or cancellation (a drop guard spawns the abort when the request future is dropped). A process crash cannot abort, so `sweep_tmp` (P8) reclaims what is left;
  - `sweep_tmp`: `ListObjectVersions` under `{prefix}/tmp/` and `ListMultipartUploads` (filtered to that prefix client-side, see the note below), paged; deletes versions and markers and aborts uploads initiated before the cutoff. MinIO, Garage and SeaweedFS all implement both calls; the conformance suite checks each one CI runs (MinIO), and the docs (Task 17) name the calls a backend must support;
  - `promote`: `HeadObject` on the target, then `CopyObject` if absent; the source is left for the caller (P4);
  - every S3 operation has a 30-second operation timeout (P6 relies on it);
  - `delete_all_versions`: `ListObjectVersions` with the key as prefix, filtered to the exact key, then `DeleteObjects` for every version and delete marker, paged.
  - `presign_get`: `GetObject` presigned for the given TTL with `response_content_disposition`.
- [ ] Credentials, from `BucketRow::credential`:
  - `default-chain`: the shared `aws-config` chain;
  - `env:<PREFIX>`: static credentials from `<PREFIX>_ACCESS_KEY_ID` and `<PREFIX>_SECRET_ACCESS_KEY`, read at client build. A missing variable is `AttachmentsUnavailable`, logged with the variable name only;
  - `secrets-manager:<arn>`: JSON `{access_key_id, secret_access_key}` through the existing `SecretReader` (make it `pub(crate)`, with a constructor for the real reader; see the note below);
  - `assume-role:<arn>[ <external id>]` (separated by a space): `aws_config::sts::AssumeRoleProvider` over the default chain, session name `okf-mcp-attachments`.
- [ ] Credential safety: no credential is ever in an error's `Display` or `Debug`. Mirror the `CredentialError` pattern.
- [ ] `scripts/test-s3.sh`:
  - modelled on `scripts/test-redis.sh` (`up`, `down`, `run`, owner label for the sweep);
  - one MinIO container per run with versioning enabled on one test bucket and off on another;
  - exports `TEST_S3_ENDPOINT`, `TEST_S3_ACCESS_KEY_ID` and `TEST_S3_SECRET_ACCESS_KEY`.
  - Add it to the `test` recipe's wrapper chain.
  - S3 tests skip with a printed reason only when the variables are unset. That can only happen outside `just test`, which always sets them.
- [ ] Tests:
  - the conformance suite against MinIO;
  - `presigned_get_downloads_with_attachment_disposition`;
  - `public_endpoint_is_the_presigned_host`;
  - `versioned_bucket_delete_all_versions_leaves_no_version` (purge's own check is Task 14's);
  - `an_upload_interrupted_before_complete_is_reclaimed_by_sweep_tmp` (upload two parts with a real `CreateMultipartUpload`, drop the client without `Complete` or `Abort`, then `sweep_tmp` with a cutoff after it: `ListMultipartUploads` is empty);
  - `env_credential_missing_variable_is_unavailable_without_values`;
  - `secrets_manager_credential_is_read_from_json` (mocked `SecretReader`);
  - `assume_role_reference_parses_external_id`;
  - `credentials_never_appear_in_errors_or_logs`.

> **Corrected (issue #1373, 2026-12-02).** Shipped in `src/attachments/store/s3.rs` and `src/attachments/credentials.rs`:
> - `assume-role` separates the external id with a space, not a comma: IAM allows commas in a role name, path and external id, and a space in none of them (round 3 review, issue #1373).
> - `S3Store::new(&BucketRow, &AwsAccess).await -> Result<S3Store, AttachmentError>` is async (assume-role and the default chain load the SDK configuration). Task 6's `Buckets` calls it, and maps the error with `AttachmentError::into_okf(bucket)` as for the filesystem store. `AwsAccess` (environment, `SecretReader`, lazily loaded SDK configuration) is built once with `AwsAccess::aws(environment)`; a missing `env:` variable arrives as `AttachmentError::Unavailable("credentials: the variable X is not set")`, so the variable name reaches the WARN log and no value does. `attachments::credentials::CredentialRef::parse` validates a row's `credential` (Task 6's admin API should call it to refuse a malformed reference at write time).
> - Visibility changes in `src/stores/credentials.rs` went a little past `SecretReader`: `CredentialError` (re-exported as `stores::StoreCredentialError`), `Environment`, `LazySdk` and a new constructor `aws_secret_reader(sdk)` are `pub(crate)` too, because the trait's signature names them.
> - The S3 client sets `request_checksum_calculation` and `response_checksum_validation` to `WhenRequired`: the SDK's default trailing CRC checksum is rejected by some S3-compatible servers.
> - **Test server.** `scripts/test-s3.sh` only starts MinIO and exports the three variables; the tests create the two buckets themselves (`test-bucket`, versioning off; `test-bucket-versioned`, on), so any S3-compatible server works. The wrapper chain of `just test` includes it, and `scripts/test_release.py` stubs it as it does the others. Each test uses a key prefix of its own.
> - **Skipping.** The conformance macro's expression may yield `Option<Fixture>` (trait `conformance::MaybeFixture`); `None` skips the test. The S3 tests print why and skip only when a `TEST_S3_*` variable is unset, which `just test` never leaves.
> - The suite is instantiated twice, as `unversioned` and `versioned` modules of `s3.rs`'s tests. Tests that need no server (`public_endpoint_is_the_presigned_host`, the credential and error-text tests) always run. `assume_role_reference_parses_external_id` tests parsing only; the STS call itself is not exercised (it needs AWS).
> - Beyond the plan's list: `a_multipart_upload_round_trips_across_parts`, `a_body_over_max_after_the_first_part_aborts_the_multipart_upload` and `a_cancelled_upload_aborts_its_multipart_upload` (the drop guard).
> - `sweep_tmp` lists multipart uploads without a server-side prefix and filters the keys itself: MinIO's `ListMultipartUploads` answers a prefix only for an exact object key (checked against the pinned image), so `{prefix}/tmp/` found nothing. The docs (Task 17) say a backend must implement `ListMultipartUploads` and may ignore its prefix.
> - The 30-second operation timeout counts retries and the whole call, so an 8 MiB part, `CompleteMultipartUpload` and a near-cap `CopyObject` must each finish within it (an uplink under about 280 KB/s fails with `Unavailable("timeout")`); it ends when a call returns, so a `get_stream` body read is not covered (Task 10 bounds downloads by `transfer_timeout`). P6 needs the bound, so it stays; **Task 17's docs must state both.**
> - stderr logging caps the AWS SDK crates at `info` (`telemetry::subscriber::AWS_SDK_CAP`): their TRACE output names the access key id while signing.
> - A failed `CompleteMultipartUpload` is aborted, but an abort cannot undo a completion the service finished after our timeout; callers put to `tmp/` keys, which `sweep_tmp` reclaims.

### Task 6: buckets registry, placement and admin surface

**Files:** create `src/store/buckets.rs`, `src/http/api/buckets.rs`, `src/cli/buckets.rs`; modify `src/attachments/buckets.rs` (Task 1's types; add the `Buckets` registry), `src/app.rs`, `src/store/catalogs.rs` (create), `src/store/stores.rs`, `src/stores/placement.rs`, `src/invalidate.rs`, `src/http/api/mod.rs`, `src/cli.rs`, `src/cli/stores.rs`.

- [ ] Startup: when attachments are enabled, upsert the `default` row from `[attachments.default_bucket]` (refusing to start on a location change to a referenced `default`, P7), then refuse to start if any `catalogs.bucket` names no row, naming the buckets. With attachments disabled, nothing is read.
- [ ] `Buckets`:
  - a moka cache of rows and one cache of clients, one build per bucket at a time (as `Stores::get`);
  - `AttachmentsUnavailable` when a client can't be built;
  - `Invalidation::Bucket { name }` sent by every row change, and each replica `forget`s that bucket.
- [ ] Placement:
  - `placement::bucket_for(conn, store) -> BucketName` returns the store row's `bucket`, else `default`;
  - `catalogs::create` writes `catalogs.bucket` in the transaction that records the store, including the two-step create (`provisioned_at`);
  - `CatalogRow` gains `bucket: BucketName`.
- [ ] Admin API, admin credentials reaching every catalog only, none in `PROVISIONER_ROUTES`:
  - `GET` and `POST /api/v1/buckets`;
  - `GET`, `PUT` and `DELETE /api/v1/buckets/{name}`;
  - `PUT /api/v1/stores/{store}/bucket` (body `{bucket}` or `null`).
- [ ] Rules for the admin surface:
  - adding or changing a bucket first builds its client and runs `head` on a probe key, refusing when unreachable;
  - `PUT` refuses a change to `backend`, `bucket`, `prefix` or `root` while a catalog or store names the bucket (P7), naming the fields; the other fields may change;
  - `DELETE` is refused while a catalog or store names the bucket, or for `default`.
- [ ] CLI: `okf-mcp buckets list|show|add|set|remove`, and `okf-mcp stores set-bucket <store> <bucket|--none>`. Update `tests/admin_parity.rs` if `buckets` falls in its scanned groups.
- [ ] Audit: the new actions from Task 3, each in the change's transaction.
- [ ] Tests:
  - `a_new_catalog_gets_its_stores_bucket`;
  - `a_store_without_a_bucket_uses_default`;
  - `changing_a_stores_bucket_affects_only_new_catalogs`;
  - `adding_an_unreachable_bucket_is_refused`;
  - `a_referenced_bucket_cannot_be_removed`;
  - `bucket_endpoints_refuse_non_admins_and_provisioners`;
  - `every_bucket_change_is_audited`;
  - `a_bucket_change_reaches_every_replica` (two-replica harness);
  - `startup_refuses_a_catalog_naming_a_missing_bucket`;
  - `a_referenced_buckets_location_cannot_change` (API and CLI);
  - `a_referenced_buckets_credential_and_download_mode_can_change`;
  - `startup_refuses_a_location_change_to_a_referenced_default`.

> **Corrected (issue #1374, 2026-12-02).** What shipped differs from the list above in these ways:
> - **The `default` bucket belongs to the configuration.** `POST /buckets` and `PUT /buckets/default` are refused (409), as is `DELETE`; change it in `[attachments.default_bucket]`. At start-up `store::buckets::seed_default` inserts the row, or updates the fields P7 allows to change (`endpoint`, `public_endpoint`, `region`, `force_path_style`, `download`, `credential`), under an advisory lock so replicas starting together agree.
> - **Where the code is.** The `buckets` table functions and `set_store_bucket` are in `src/store/buckets.rs` (`src/store/stores.rs` is unchanged); `placement::bucket_for` is in `src/stores/placement.rs`; `App` gets `buckets()` and, with attachments enabled, `App::load` seeds `default` and refuses to start while a catalog names a bucket with no row (the error names the buckets).
> - **`PUT /buckets/{name}` replaces every setting** (the body is `POST`'s without `name`) and `okf-mcp buckets set` takes the same flags as `add`; an unchanged row is no change (nothing recorded, no invalidation). Unknown body keys are refused.
> - **The reachability check is `Buckets::probe`**: it builds the client and `head`s a random `tmp/` key. On S3 a `HEAD` cannot tell a missing bucket from a missing key, so a mistyped S3 bucket name that the credential can still list is found at first upload, not at add time. The refusal is fixed text that names no host, directory or credential.
> - **The CLI's check runs locally.** `okf-mcp buckets add|set` probes from the CLI process's own environment, not the server's; run it where the server runs (inside its container). The REST routes probe from the server.
> - **Write-time checks beyond the plan:** a filesystem `root` must be an absolute UTF-8 path without `..`; `endpoint` and `public_endpoint` must carry no user name or password; the credential reference is parsed with `CredentialRef::parse`.
> - **Audit details never carry values:** `bucket.changed` lists the changed field names, `store.bucket_changed` the old and new bucket names.
> - **Not changed:** `tests/admin_parity.rs` (`buckets` is not in `SCANNED_GROUPS`); the parity table and the API reference for these routes are Task 17's.

### Task 7: write-path rules for attachment paths (P3)

**Files:** create `src/attachments/readiness.rs` (`try_mark_ready`), `tests/support/attachments.rs` (the test fixtures above); modify `src/attachments/mod.rs`, `src/write.rs`, `src/okf/ops/mod.rs`, `src/okf/ops/content.rs`, `src/okf/paths.rs`, `src/okf/ops/moves.rs`, `src/okf/ops/delete.rs`, `src/mcp/changesets.rs` (revert), `src/store/catalogs.rs` (a catalog created while attachments are enabled is ready at creation, P9).

- [ ] `attachments::readiness::try_mark_ready(app, catalog: &CatalogRow) -> Result<Readiness, OkfError>`, where `Readiness` is `Ready` or `Blocked { paths: Vec<String> }`, as P9 describes. `catalogs::create` sets `attachments_ready_at` in its catalog-store transaction when attachments are enabled (a new catalog has no paths to check).

- [ ] **The minimum carrying behaviour lives here** (review of PR #1365, round 17), so this task's owning-concept check never strands a concept that has attachments. Today `delete_concept` removes only the concept (`src/okf/ops/delete.rs:93`) and `move_concept` renames only the concept (`src/okf/ops/moves.rs:105`). Here:
  - `delete_concept` also deletes every path under the concept's `<stem>.files/`;
  - `move_concept` also renames every `<stem>.files/<name>` to the new stem's `.files/<name>`, rewriting no content;
  - both run with `AttachmentAuthority::Attachment`, and both only in a ready catalog (P9); elsewhere they behave as today.
  Relinking inbound links to moved attachments, the delete warning for links to them, and `move_attachment` stay in Task 11.

- [ ] **A transaction-aware staging boundary** (prerequisite for Task 8's atomic ingest, review of PR #1365). `apply_audited` begins its own store transaction (`src/write.rs:201`) and commits it (`:319`), so ingest cannot wrap it. Add `write::apply_staged(ctx, changeset, by, audit, staged: Staged<T>)`, where
  ```rust
  /// Runs on the write's store transaction after `lock_catalog` and
  /// `changesets::lock`, and before the op is computed or any entry is upserted
  /// (P6's lock order: digest locks before entry-row locks). Its value is handed
  /// to the op builder; an error rolls the whole write back.
  pub type StoreHook<T> = Box<
      dyn for<'c> FnOnce(&'c mut StoreTx) -> BoxFuture<'c, Result<T, OkfError>> + Send,
  >;

  /// The op `apply` takes today as a generic `F`, boxed so a builder can
  /// return it. `Box<dyn ..>` is `'static` unless it says otherwise.
  pub type OpFn = Box<
      dyn FnOnce(&MemWorkspace, &OpContext<'_>) -> Result<OpOutcome, OkfError> + Send,
  >;

  /// What to stage: an optional hook, and a builder that turns the hook's value
  /// (`None` when there is no hook) into the op, so values decided under the
  /// hook's locks reach the content written.
  pub struct Staged<T> {
      pub hook: Option<StoreHook<T>>,
      pub op: Box<dyn FnOnce(Option<T>) -> OpFn + Send>,
  }
  ```
  > **Corrected (issue #1375, 2026-12-01).** `StoreHook<T>` takes `&'c mut StoreTx` (`src/stores/tx.rs`), not `&mut PgConnection`: a store transaction is a `StoreTx`, which has no `Deref` to the raw connection but implements `Executor` for `&mut StoreTx`, so a hook runs its queries with `&mut *tx`. **Task 8's `ingest::finalize` therefore takes a generic executor (`C: Send, for<'c> &'c mut C: sqlx::PgExecutor<'c>`, as `changesets::lock_catalog` does), not `&mut PgConnection`.**
  `apply_audited(.., op)` keeps its generic signature and becomes `apply_staged(.., Staged::<()> { hook: None, op: Box::new(move |_| Box::new(op) as OpFn) })`. The hook runs after the account transaction, `lock_catalog` and `changesets::lock` (the acquisition order at `src/write.rs:195` is unchanged), **before the op is computed** (today at `src/write.rs:238`, now moved after the hook) and before any entry is upserted (`:285`), and takes no other connection.
  - **This is how a manifest learns its incarnation** (review of PR #1365, round 25). Ingest's hook runs `finalize`, which under the digest lock either inserts the blob row with a new incarnation or keeps the existing row's, and returns `Vec<Finalized { sha256, size, incarnation }>`. The op builder then writes `Manifest::Live` with exactly that incarnation. No incarnation is generated during preparation or read before the digest lock.

- [ ] `OpOutcome` gains `attachment_authority: AttachmentAuthority` (`None` by default; `Attachment` for the attachment ops and `move_concept` / `delete_concept`; `HistoryRevert` for `revert`). `write::apply` refuses with `InvalidPath` any touched attachment path when the authority is `None`, naming the attachment tools in the message.
  > **Corrected (issue #1375, 2026-12-01).** Shipped details later tasks rely on:
  > - **The manifest flag is not on `EntryRow`.** `upsert_entry` resets `changeset_entries.attachment_manifest` to false on every upsert, and `write::apply_staged` then calls `changesets::mark_manifest_entry` for each entry whose path parses as an `AttachmentPath` and whose op had authority `Attachment` or `HistoryRevert`. **Task 9's publish must read `changeset_entries.attachment_manifest` and write it to `revisions.attachment_manifest` (and carry it for a delete's revision as false).** No `EntryRow` constructor changed.
  > - **`history::RevisionContent` gains `attachment_manifest`** (`content_at`), and `history::has_manifest_revision(executor, catalog, path, bytes)` is what `HistoryRevert` checks under the write's lock. `revert` also pre-checks the revision's flag (when the catalog is ready) so it can name the revision; `apply` stays authoritative.
  > - **A ready catalog's guard** (`write::check_attachment_paths`): a touched path in a `.files` tree needs authority (else `InvalidPath` saying only the attachment tools write there; it names no tool, so Task 8 may name its tools freely); a path left present must parse as an `AttachmentPath` (a nested path never does) and have its owning concept present; a removed `.md` path must leave no files under its `.files` folder. A catalog that is not ready runs none of it. `move_concept` and `delete_concept` grant `Attachment` authority only when the concept has files under its `.files` folder, so a bare concept's op cannot write there (review of PR #1480).
  > - **`Stores::with_attachments_enabled(bool)`** (set where `Stores` is built from the configuration: `App::load` and the CLI) is what `catalogs::create_in_with` reads, so a catalog created while attachments are enabled gets `attachments_ready_at = now` in its starter `catalog_state` INSERT, and its starter files use `Derived::of_path(path, doc, true)`. `catalogs::create` (test-only) and a `Stores` built without the call create catalogs that are not ready.
  > - **Fixtures are shared**: `tests/support/attachments.rs` is also `#[path]`-included by `src/write_attachment_tests.rs` (the crate declares `extern crate self as okf_mcp` under `cfg(test)`), so lib tests and integration tests use one copy. They take a `&PgPool` on the catalog's store (`db::store_pool(accounts pool)` in lib tests).
  > - **`try_mark_ready` does not check `[attachments] enabled`**; its callers (Task 9's publish, Task 8's first attachment tool call) do. It caps `Blocked.paths` at 20, sorted. An open changeset entry that only deletes a path (`content IS NULL`) does not block; the published document it deletes does, until that publish lands.
  > - **Still on `Derived::of`** after this task: `store/publish.rs` (Task 9), `store/import.rs` (Task 13) and `store/repair.rs` (index files only, never attachment paths, so it may stay).
- [ ] Under `HistoryRevert`, every touched attachment path's new content must equal, byte for byte, the content of a stored revision of that same path (or be a deletion), which `revert` already reads from history. `revert` (`src/mcp/changesets.rs:1016`) sets the authority; add `src/mcp/changesets.rs` to this task's files.
- [ ] `paths::new_concept_path` and every op that creates a concept refuse a path inside a `.files` directory.
  > **Corrected (issue #1375, 2026-12-01).** The refusal applies only in a ready catalog, so every existing catalog behaves as before (the brief for this task). Readiness reaches the pure ops through a new `Workspace::attachments_ready()` (default `false`; `MemWorkspace::with_attachments_ready` sets it, and `with_changes` keeps it), which `write::run` sets on its scratch copy from the value read under `catalog_state ... FOR KEY SHARE` (`changesets::lock_catalog_ready`). `OpContext`, `create_concept`, `move_concept`, `delete_concept`, `split_concept` and `new_concept_path` keep their signatures. `paths::in_files_tree(path)` (true when any non-final segment ends in `.files`) is the one rule, used by `new_concept_path`, the write guard and `readiness`'s SQL (`(^|/)[^/]*\.files/`). `paths::files_directory(concept)` names `<stem>.files`.
- [ ] Every attachment path that is **present in the post-op workspace** must have its owning concept there too. Attachment paths the op removed are exempt, so `delete_concept` and the old paths of `move_concept` pass. The check is in `write::apply`, so move and delete are held to it too (review of PR #1365).
- [ ] Manifest content gets the existing secret rule, which is harmless JSON. The frontmatter rule doesn't apply, since the file isn't markdown.
- [ ] Tests:
  - `edit_document_cannot_write_an_attachment_path`;
  - `create_concept_refuses_a_files_directory`;
  - `an_attachment_without_its_concept_is_refused`;
  - `attachment_ops_may_write_attachment_paths`;
  - `delete_concept_with_attachments_passes_write_apply` and `move_concept_with_attachments_passes_write_apply`, both through `write::apply`, not only the pure ops, with the attachments seeded by `seed_manifest` (no ingest exists yet);
  - `revert_restores_an_attachment_revision` and `revert_restores_a_purged_tombstone`, through the real `revert` tool, with the revisions seeded by `seed_manifest` (the tombstone too: purge is Task 14);
  - `a_catalog_created_while_enabled_is_ready`;
  - `try_mark_ready_names_the_blocking_paths`;
  - `revert_authority_refuses_content_not_in_history` (an op with `HistoryRevert` writing a manifest no revision holds is refused);
  - P9, moved here from Task 3 (this task implements the guard, `HistoryRevert`, `try_mark_ready` and the fresh readiness read):
  - `legacy_files_content_keeps_its_kind_and_stays_editable` (with attachments enabled, `example.files/notes.txt` and `example.files/inner.md` in a catalog that is not ready: `get_concept`, `edit_document` and `delete_concept` work on them as before);
  - `a_ready_catalog_refuses_ordinary_files_writes_while_disabled` (`try_mark_ready` succeeds, attachments are then disabled: `edit_document` on a `.files/` path is still refused);
  - `a_legacy_revision_cannot_be_reverted_into_a_ready_catalog` (move `example.files/notes.txt` out, publish and call `try_mark_ready`, then `revert` to the old revision: refused, naming the revision);
  - `a_nested_files_path_is_refused_to_ordinary_writes_in_a_ready_catalog` (`edit_document` on `example.files/sub/notes.txt` and on `a.files/b.files/c.txt`: refused; `attach` to the same names is Task 8's test);
  - `in_files_tree_matches_any_ancestor` (hegel: any path with a `.files` ancestor segment, at any depth);
  - `a_legacy_revision_published_while_readiness_waits_cannot_be_reverted` (deterministic, start order different from lock order: `try_mark_ready`'s transaction starts first; a publish then writes a legacy `.files/` revision and removes the live path; then `try_mark_ready` takes its locks and marks the catalog ready; `revert` to that legacy revision is refused because its flag is false);
  - `a_revert_to_a_flagged_manifest_revision_succeeds_whatever_its_timestamp`;
  - `a_legacy_write_racing_the_readiness_transition` (deterministic, both orders: an ordinary `edit_document` on `example.files/notes.txt` holds its `FOR KEY SHARE` while `try_mark_ready` starts; the catalog ends either not ready with the entry staged, or ready with the write refused, never ready with plain text staged);
  - `the_store_hook_runs_before_any_entry_upsert` (the hook observes the changeset's entries unchanged);
  - `the_op_builder_receives_the_hook_value`;
  - `a_failing_store_hook_rolls_back_the_entries_and_audit` (a hook that inserts a row and then errors: neither the row, the entries nor the audit entry remain).

### Task 8: ingest, the upload route, `attach` and `attach_inline`

**Files:** create `src/attachments/ingest.rs`, `src/http/attachments.rs`, `src/mcp/attachments.rs`; modify `Cargo.toml` (`infer`), `src/http/mod.rs`, `src/mcp/mod.rs`, `src/mcp/reference.rs`, `src/app.rs`.

- [ ] Ingest is split into byte preparation and transaction-local finalization (review of PR #1365, round 3), so the upload route, `attach_inline` and import (Task 13) share it:
  - `ingest::prepare(app, catalog: &CatalogRow, Source, changeset_id: Option<i64>) -> Prepared { intent: Uuid, sha256, size, has_text: bool, media_type_sniffed }`: P4 steps 1-2 and text capture with the secret scan, outside any transaction. Captured text is written to the intent row's `captured_text` with `sha256`, never kept in `Prepared`, so preparing many files holds no text in memory (review of PR #1365, round 8); capture itself still buffers at most `text_capture_max` for one file at a time. `Source` (shared types above) has all three variants here, `File` included, so Task 13 only calls it: a `File` is read through `tokio::fs::File` and `ReaderStream` on the same path as a stream, with its length as the cap.
  - `ingest::finalize(conn: &mut PgConnection, catalog: &CatalogRow, store: &dyn AttachmentStore, prepared: &[Prepared], published_at: Option<DateTime<Utc>>)`: P4 step 3's database and object work for each prepared file, on the caller's transaction. It takes `catalog_state` `FOR KEY SHARE`, then the digest locks through `lock_digests` (sorted, deduplicated lock keys, P6; no deadlock between two multi-file callers, even across catalogs), then each intent `FOR UPDATE` (a missing intent refuses the whole call before any object is written), then promotes each content object if absent, upserts the blob rows (`published_at` set when given, never cleared; an existing row keeps its incarnation, a new one gets a fresh UUID), returns each file's `Finalized { sha256, size, incarnation }`, moves text with `INSERT INTO attachment_text .. SELECT captured_text FROM attachment_uploads` (no round trip through the process) and marks the intents finalized (P4 step 3).
  - `ingest::cleanup_tmp(conn, store, &[Prepared])`: P4 step 4 after the caller's commit: each temporary copy's versions, then its finalized intent row.
  - `ingest::stage(app, &Pinned, &AttachmentPath, Source, declared_type: Option<&str>, by)` (the upload route passes `grant.media_type`) `-> StagedAttachment { path, sha256, size }` is the single-file changeset path: `prepare`, then `write::apply_staged` with a `Staged` whose hook runs `finalize(.., None)` and whose op builder stages the manifest with the returned incarnation, then `cleanup_tmp`.

  > **Corrected (issue #1376, 2026-12-02).** The shipped signatures differ from the five bullets above (read `src/attachments/ingest.rs`; the doc comments are authoritative). The reasons are mechanical: `apply_staged` needs a `ToolContext` and a handle, and object keys need the bucket's prefix, which `finalize` and `cleanup_tmp` therefore take from a `BucketHandle`.
  >
  > - `prepare(app: &App, catalog: &CatalogRow, source: Source, target: &Target) -> Result<Prepared, OkfError>`, where `Target { changeset_id: Option<i64>, path: &str }` (the path names the file in a secret-scan refusal; import passes `changeset_id: None` and the entry's path). It opens the bucket itself (`BucketHandle::open(app, &catalog)`), inserts the intent, streams to `tmp/{id}`, classifies, scans, checks the quota and records `sha256`, `captured_text` and `media_type_sniffed` on the intent. On any error it removes its own tmp object and intent row (best effort), so a failed `prepare` leaves nothing.
  > - `finalize<C>(conn: &mut C, finalizing: &Finalizing, prepared: &[Prepared]) -> Result<Vec<Finalized>, OkfError>`, with `Finalizing { catalog_id: i64, bucket: &BucketHandle, now: DateTime<Utc>, published_at: Option<DateTime<Utc>> }` (not `catalog`, `store` and a bare `published_at`). `C` is a generic executor, as Task 7's note says.
  > - `cleanup_tmp(db: &CatalogDb, bucket: &BucketHandle, prepared: &[Prepared])` takes the catalog's store (`CatalogDb`), not a connection: it runs after the caller's commit and uses its own statements.
  > - `stage(ctx: &ToolContext, pinned: &Pinned, path: &AttachmentPath, source: Source, declared_type: Option<&str>, by: Option<&str>) -> Result<StagedAttachment, OkfError>`; `stage_with_fault` adds a `Fault` closure that runs in the hook after the blob upsert (the fault hook Task 9's races use). A failure after `prepare` (including a fault) leaves the intent row and `tmp/{id}` for the sweep.
  > - `ingest::catalog_row(app, id)`, `ingest::ensure_ready(app, &CatalogRow)` (runs `try_mark_ready`; a `Blocked` catalog is refused naming the paths) and `ingest::check_quota(app, db, catalog_id, &Digest, size)` are public here; Tasks 9 and 13 reuse them.
  > - **`lock_digest`, `lock_digests` and `ATTACHMENT_LOCK_NAMESPACE` did not exist before this task** (P6 describes them as if they did); they are created in `src/attachments/mod.rs` here, with the key function `digest_lock_key`.
  > - Text is scanned whenever the whole body is kept (at most `text_capture_max`) and is UTF-8 without NUL, whatever type the magic bytes name (a PEM block sniffs as `application/x-x509-ca-cert`); it is *captured* for search only when the sniffed type is `text/*`.
  - it follows P4: intent row, then `tmp`, then digest, then one store transaction that promotes and:
    1. upserts `attachment_blobs`;
    2. inserts `attachment_text` when captured;
    3. stages the manifest with an attachment op;
    4. marks the intent row finalized (it is deleted after commit, once every version of `tmp/{id}` is gone: P4 step 4).

    These are one transaction: `write::apply_staged` (Task 7) with a `StoreHook` that takes the digest lock (P6), locks the intent, promotes the content object if absent, upserts the blob row, inserts the text and marks the intent finalized, then hands the incarnation to the op builder, which stages the manifest. After commit, every version of `tmp/{id}` is deleted and then the intent row (P4 step 4).
- [ ] Quota at staging:
  - `published bytes + size` (if the digest is not already counted) must not exceed `catalogs.attachment_quota`, else `default_catalog_quota`;
  - otherwise `AttachmentQuotaExceeded`, and the tmp object and intent are removed.
- [ ] Text capture (spec Decision 17):
  - sniff with `infer` (add it) plus a UTF-8 check;
  - capture when the type is text-like and the size is at most `text_capture_max`;
  - run `scan_secrets(path, text)`, and refuse on any finding with the existing `SecretDetected`, removing the objects;
  - binary files are not scanned.
- [ ] `PUT /attachments/upload/{token}`:
  - routed in `open`, outside the 1 MiB body limit and request timeout, with `transfer_timeout`;
  - a semaphore of `max_concurrent_transfers` (503 with `Retry-After` when full);
  - drains at shutdown like the import route.
  - Before reading, it verifies the token, re-checks that the user still has write access to the catalog and that the changeset is open and theirs, and refuses a `Content-Length` over the grant's `max` with 413.
  - Responses: 201 `{path, sha256, size}`; 401 (one body, any token failure or lost access); 409 (changeset closed); 413; 503.
  > **Corrected (issue #1376, 2026-12-02).** Design as built (`src/http/attachments.rs`): the route is mounted only when `attachment_key()` is set (attachments enabled with a signing key), so it answers 404 otherwise, and `src/http/open_routes_tests.rs` lists it with a `Needs::Attachments` that no probe setup mounts. After `verify_upload` it builds the user's principal with `App::session_principal(&grant.user)` (none: 401), loads the changeset by id, requires its catalog to be the grant's, and calls `ToolContext::changeset(handle, Access::Write)`, the same admission a tool call gets. Access refusals (unknown, forbidden, unlock needed, suspended) are one fixed 401 body; a closed changeset keeps its 409 and an outage its 503/500. A full transfer cap or a `transfer_timeout` is a 503 with `Retry-After: 5`. "Drains at shutdown" needs no code: axum's graceful shutdown waits for the request, so a transfer past `transfer_timeout` is the only thing cut. `attach` also requires `public_url` (the link has to name the server), else it points to `attach_inline`; both tools are classed `STAGED_DESTRUCTIVE` in `src/mcp/annotations.rs`.
- [ ] Tools, registered only when attachments are enabled (removed in `OkfServer::new` otherwise, as `feedback` is):
  - `attach(changeset, concept, filename, media_type?)` returns `{upload_url, expires_at, max_bytes, command}`. Its description includes the sandbox-egress advice and points to `attach_inline` for small text;
  - `attach_inline(changeset, concept, filename, text?, base64?, media_type?)`, exactly one of `text`/`base64`, at most `inline_max` decoded.
- [ ] Tests:
  - `upload_stages_a_manifest_and_a_blob`;
  - `duplicate_uploads_share_the_incarnation` (the same bytes attached as `a.txt` and then `b.txt`, in one changeset and again in two: both staged manifests carry the blob row's one incarnation; that both then publish live is Task 9's test);
  - `attach_refuses_nested_files_names` (`attach` to `example.files/sub/notes.txt` and `a.files/b.files/c.txt`: refused as invalid paths);
  - `prepare_streams_a_file_source` (a 20 MiB `Source::File`: the digest and size match, and the bytes are read in chunks, not whole);
  - `attachment_tools_refuse_in_a_catalog_that_is_not_ready_naming_the_paths`;
  - `content_written_while_disabled_is_not_reinterpreted_when_enabled` (a server with attachments disabled creates a catalog and publishes `example.files/notes.txt`; attachments are then enabled: the catalog is not ready, the file keeps its kind, and the attachment tools refuse naming it);
  - `versioned_bucket_ingest_leaves_no_tmp_version` (moved from Task 5, which has no ingest yet: after an upload, `ListObjectVersions` under `tmp/` is empty; Task 14 adds the same assertion for the content key after a purge);
  - `upload_keeps_the_declared_media_type_and_captures_by_the_sniffed_one` (`attach(.., media_type: "text/x-custom")` for a PNG: the manifest says `text/x-custom`, no text is captured because the sniffed type is binary);
  - `same_bytes_twice_store_one_blob`;
  - `declared_oversize_is_413_without_reading`;
  - `streamed_oversize_is_413_and_leaves_nothing`;
  - `quota_exceeded_leaves_nothing`;
  - `a_secret_in_a_text_attachment_is_refused`;
  - `binary_attachments_are_not_captured`;
  - `lost_write_access_rejects_a_valid_token`;
  - `closed_changeset_is_409`;
  - `transfer_cap_answers_503`;
  - `attach_inline_rejects_both_or_neither`;
  - `tools_are_hidden_when_disabled`;
  - `ingest_writes_roll_back_together` (a fault in the hook after the blob upsert: no blob row, no text, no staged manifest, and the intent row remains for the sweep);
  - `finalize_refuses_a_missing_intent_before_writing_any_object` (the intent row deleted between prepare and finalize: refused, and no content object exists for the digest).
  - The sweep and catalog-cleanup races (`an_upload_racing_a_sweep_of_the_same_digest_keeps_its_bytes`, `ingest_finalize_refuses_when_catalog_cleanup_removed_its_intent`, `a_crash_after_promote_is_finished_by_the_sweep`) are Task 9's tests, since Task 9 builds the sweep and the cleanup. This task provides the fault hook they use.

### Task 9: publish, quota re-check, sweep and quota overrides

**Files:** modify `src/store/publish.rs`, `src/housekeeping.rs`, `src/store/cleanups.rs`, `src/store/catalogs.rs`, `src/http/api/catalogs.rs`, `src/cli.rs` (`CatalogCommand` gains `Quota`); create `src/attachments/sweep.rs`.

- [ ] `publish`, inside its transaction after the catalog lock:
  - collects the digests named by the changeset's attachment manifests;
  - re-checks the quota against published bytes plus not-yet-published digests (`AttachmentQuotaExceeded`, nothing published);
  - sets `published_at` on those `attachment_blobs` rows;
  - **re-validates every live manifest it is about to write against fresh state under the catalog lock**, which purge also takes, so the two serialize (review of PR #1365, round 5). A manifest whose digest has no `attachment_blobs` row, **or whose row has a different `incarnation`**, was purged after it was read: a move, split or revert can copy a live manifest it read before the purge, and the same bytes may since have been uploaded again under a new incarnation (review of PR #1365, round 24). Only manifests carrying the current incarnation are live. It is written as the `Purged` tombstone instead and listed in the publish report's warnings, so the purge's intent survives and the publish still succeeds. Staging-time reads are never trusted for this; only publish writes manifests to history;
  - checks the owning-concept rule (P3) against the merged workspace it is about to publish: every live attachment path's `<dir>.md` must exist there, else the publish is refused (`OkfError::Refused`, naming each orphan and its missing concept) and nothing is written (review of PR #1365, round 3).
- [ ] `Task::PruneAttachments`, per store, hourly:
  - removes P4 intents older than 24 hours;
  - removes P5 unpublished blobs older than 24 hours that no open changeset entry names. The reference scan casts only entries that must be manifests (review of PR #1365, round 12): it joins `catalog_state` with `attachments_ready_at IS NOT NULL` and keeps entries whose path matches the direct-child shape `^([^/]+/)*[^/]+\.files/[^/]+$` (the guard above leaves no other `.files/` entry in a ready catalog; the regex is a second line of defence) and whose `content IS NOT NULL` (a deletion has none) and `attachment_manifest` is true (P9's marker) before `convert_from(content,'UTF8')::jsonb->>'sha256'`. In a ready catalog, P3's guard and P9's readiness check ensure that every such entry is a manifest. A catalog that is not ready has no blobs to sweep.
  - Each candidate is handled in its own store transaction under its digest lock (P6): re-check eligibility, delete every version of the object(s), delete the rows, commit. A failed delete rolls back, so the candidate is retried next slot.
  - Per bucket, not per store: `sweep_tmp(now - 24h)` on every bucket row (P8). This covers a P4 step 4 failure, a crash mid-stream (incomplete multipart uploads), and the `tmp/` objects of a catalog deleted mid-upload, without the intent row or any upload id being recorded.
- [ ] **Objects go before a deleted catalog's rows** (review of PR #1365). `CleanupStores` (`src/store/cleanups.rs`) drops `catalog_state` and cascades, which would erase the object inventory while the objects remain. For kind `catalog`, before that delete:
  1. read the bucket from the registry row (kept until the cleanup finishes, catalog stores P6);
  2. in batches of 1000, each digest under its lock (P6), delete every version of the objects named by `attachment_blobs` (the content key) and `attachment_uploads` (both `tmp/{id}` and, when `sha256` is set, the content key: after a crash between promotion and staging the intent is the only record of that object), then those rows;
  3. in one transaction: `SELECT .. FOR UPDATE` on `catalog_state` (waits for any finalize holding `FOR KEY SHARE`), re-check that no `attachment_blobs` or `attachment_uploads` row remains for the catalog (if one does, a finalize committed meanwhile: commit nothing and loop to step 2), then drop `catalog_state` as today.

  If the bucket is unreachable, the row stays, `attempts` counts up, and the next run resumes where it stopped. The existing retry, give-up logging and "name reserved until done" behaviour then apply unchanged.
- [ ] Quota override:
  - `PUT /api/v1/catalogs/{name}/attachment-quota` (body `{bytes}` or `null`), admin only;
  - CLI `okf-mcp catalog quota <name> <size|--default>`;
  - audited as `catalog.quota_changed`.
- [ ] Tests:
  - `publish_marks_blobs_published`;
  - `two_changesets_cannot_exceed_the_quota_together`;
  - `publish_refuses_an_attachment_whose_concept_another_changeset_deleted` (A stages an attachment, B deletes the concept and publishes, A's publish is refused);
  - `publish_refuses_an_attachment_whose_concept_another_changeset_moved`;
  - `publish_tombstones_a_manifest_whose_blob_is_gone` (`seed_manifest`, a move stages a copy, `drop_blob`, publish: the copy is written as a tombstone and the report warns);
  - `publish_tombstones_a_manifest_with_a_stale_incarnation` (as above, then the same bytes are attached again under a new incarnation before the publish: the old copy becomes a tombstone, the new upload stays live). The end-to-end versions with a real purge are Task 14's tests;
  - `duplicate_uploads_both_publish_live` (Task 8's shared-incarnation case, published: neither manifest is tombstoned);
  - `an_upload_racing_a_sweep_of_the_same_digest_keeps_its_bytes` (deterministic interleaving: the sweep holds the digest lock and deletes the object while the upload waits; the upload then re-copies, and the content object exists with bytes that hash to the digest; moved from Task 8);
  - `ingest_finalize_refuses_when_catalog_cleanup_removed_its_intent` (deterministic: prepare completes, the catalog is deleted and `CleanupStores` runs, then finalize: it refuses, and no content object exists for the digest; moved from Task 8);
  - `a_crash_after_promote_is_finished_by_the_sweep` (Task 8's fault hook drops the transaction after promotion, then the sweep removes the object and the intent; moved from Task 8);
  - `discarded_uploads_are_swept_after_a_day`;
  - `a_blob_staged_in_an_open_changeset_is_kept`;
  - `stale_intents_remove_tmp_and_unreferenced_blobs`;
  - `finalized_intents_are_retried_every_run_and_never_touch_the_content_key`;
  - `the_bucket_sweep_reclaims_a_crashed_multipart_upload` (MinIO);
  - `moving_the_legacy_content_out_makes_the_catalog_ready_at_publish` (moved from Task 3; publish runs `try_mark_ready` after its commit);
  - `the_sweep_ignores_legacy_non_json_files_entries` (catalog A is not ready and has an open entry `example.files/notes.txt` holding plain text; catalog B on the same store has an eligible unpublished blob: the sweep completes without a cast error and removes B's blob);
  - `a_younger_intent_protects_its_digest`;
  - `quota_override_is_admin_only_and_audited`;
  - `deleting_a_catalog_deletes_its_objects_then_its_rows`;
  - `deleting_a_catalog_right_after_a_crash_after_promote_removes_the_promoted_object` (no sweep run first);
  - `catalog_deletion_racing_finalize_leaves_no_untracked_object` (deterministic, both orders: cleanup between prepare's digest update and finalize, and finalize holding its locks while cleanup reaches step 3; afterwards the bucket holds no content object for the catalog);
  - `catalog_cleanup_survives_a_bucket_outage_and_resumes` (`MemoryStore::fail_next` during cleanup: rows and inventory kept, the next run finishes, and no object remains).

> **Corrected (issue #1377, 2026-12-02).** What shipped differs from the text above in these ways; the code is authoritative.
>
> - **Where the checks live.** The publish-time checks are `attachments::publish::{revalidate, check_owners}` (new `src/attachments/publish.rs`), called from `src/store/publish.rs`. `revalidate` takes the quota as an argument; publish reads it through the account transaction it already holds, with `ingest::catalog_quota(executor, catalog_id, default)`, which `ingest::check_quota` now shares. The manifest flag is read with `changesets::manifest_paths(executor, changeset_id)` (a set of paths), not a field on `EntryRow`; `RevisionRecord` gains `attachment_manifest`.
> - **`prune_attachments` has two halves.** Per store: finalized intents, stale intents and unpublished blobs (`sweep::sweep_store(app, db, wait)`, at most 500 candidates per kind per pass). In the cluster job: `sweep::sweep_buckets(app)` calls `sweep_tmp(now - 24h)` on every `buckets` row. Both do nothing while `[attachments]` is disabled.
> - **Catalog cleanup.** `cleanups::run_with_buckets(stores, Some(&Buckets), now)` is the entry point housekeeping uses; `cleanups::run(stores, now)` is the same without a bucket registry, and then keeps a catalog that still has attachment rows for a later run. The objects are removed by `sweep::remove_catalog_objects(db, &BucketHandle, catalog_id, wait)`; `sweep::bucket_of(accounts, buckets, catalog_id)` reads the registry row's bucket. `BucketHandle::open_named(buckets, &BucketName)` opens a bucket by name.
> - **Quota override.** `catalogs::set_attachment_quota(pool, name, Option<u64>, &AuditActor, now)` returns the previous override. The API refuses every credential that is not an admin key reaching every catalog (an owner may not raise their own limit).
> - **Test names.** Tests shipped under these names: `publish_marks_blobs_published` is `publish_marks_the_digests_published_and_flags_the_revision`; `publish_tombstones_a_manifest_whose_blob_is_gone` and `..._with_a_stale_incarnation` are `publish_tombstones_a_manifest_whose_bytes_were_purged` and `publish_tombstones_a_manifest_of_another_incarnation`; `publish_refuses_an_attachment_whose_concept_another_changeset_deleted` is `..._is_deleted_by_another_changeset`; `ingest_finalize_refuses_when_catalog_cleanup_removed_its_intent` is `finalize_refuses_when_catalog_cleanup_removed_its_intent`; `quota_override_is_admin_only_and_audited` is `only_an_every_catalog_admin_may_set_a_quota` plus `an_admin_sets_and_clears_a_quota_and_each_change_is_audited`; `deleting_a_catalog_deletes_its_objects_then_its_rows` is `deleting_a_catalog_removes_its_objects_before_its_rows`; `a_blob_staged_in_an_open_changeset_is_kept` is `an_unpublished_blob_named_by_an_open_manifest_is_kept`; `discarded_uploads_are_swept_after_a_day`, `stale_intents_remove_tmp_and_unreferenced_blobs` and `a_crash_after_promote_is_finished_by_the_sweep` are covered by `a_stale_unfinalized_intent_loses_its_objects_and_row`, `an_unpublished_unreferenced_blob_is_removed_with_its_object` and `a_finalized_intent_loses_only_its_temporary_copy`. One behaviour is not exercised: the stale-incarnation test does not re-attach the bytes to assert the new upload stays live (it asserts the tombstone and that the blob stays unpublished).
> - **Tests.** `the_bucket_sweep_reclaims_a_crashed_multipart_upload` is not written here: it needs an S3 server (MinIO). It is covered in two halves: Task 5's `an_upload_interrupted_before_complete_is_reclaimed_by_sweep_tmp` (`src/attachments/store/s3.rs`) reclaims an interrupted multipart upload through `sweep_tmp` on MinIO, and `old_tmp_objects_are_swept_by_age_in_every_bucket` (`src/attachments/sweep_tests.rs`) exercises `sweep_buckets` with age-based cleanup of one filesystem bucket (no test covers several buckets in one pass). `finalized_intents_are_retried_every_run_and_never_touch_the_content_key` is `a_finalized_intent_loses_only_its_temporary_copy`: its first pass fails on the temporary copy and leaves the row, a later pass removes the copy, and the content object is never touched (that test also covers `a_crash_after_promote_is_finished_by_the_sweep`, above). `catalog_deletion_racing_finalize_leaves_no_untracked_object` is covered by `catalog_cleanup_waits_for_a_finalize_then_removes_what_it_committed` (a finalize holds the catalog row `FOR KEY SHARE`, the cleanup waits on it, the finalize commits a blob, and the cleanup removes it before dropping the catalog) and `finalize_refuses_when_catalog_cleanup_removed_its_intent`; the other order (cleanup between prepare and finalize) is the second test. `catalog_cleanup_survives_a_bucket_outage_and_resumes` makes the object's directory read-only instead of `MemoryStore::fail_next` (`Buckets` has no seam for a memory store). Later tasks that need either should add them with the infrastructure they bring.

### Task 10: downloads, `get_attachment`, and `get_concept` listing

**Files:** modify `src/http/attachments.rs`, `src/mcp/attachments.rs`, `src/mcp/documents.rs`, `src/mcp/reference.rs`.

- [ ] `get_attachment(path, catalog?, revision?, changeset?, inline?)`:
  - in a catalog that is not ready, first runs the readiness check and refuses as `attach` does (P9);
  - reads the manifest (current, at `revision`, or staged in `changeset`) and checks read access;
  - for a `Purged` manifest, or a `Live` one whose incarnation no longer matches the blob row (a stale copy, Task 9), returns `AttachmentPurged`;
  - otherwise returns `{path, sha256, size, media_type, download_url, expires_at}`;
  - with `inline: true`, returns `text` for a captured text attachment of at most `inline_max`, else an error saying why and pointing to `download_url`.
- [ ] URL choice by the catalog's bucket `download`:
  - `presign`: `presign_get` with `DOWNLOAD_LIFETIME` and `attachment; filename*=UTF-8''<percent-encoded name>`. Access is checked when the URL is minted only; S3 redeems it without the server, so a revocation takes effect for presigned URLs within `DOWNLOAD_LIFETIME` (5 minutes). This window is the documented contract (spec Decisions 13 and 16, review of PR #1365);
  - `proxy`: a `GET /attachments/download/{token}` URL on the server's `public_url`.
- [ ] `GET /attachments/download/{token}`:
  - verifies the token, re-checks read access, and answers 410 unless the digest's blob row still has the grant's `incarnation`;
  - streams `get_stream` with `Content-Type` (the manifest's), `Content-Length`, `Content-Disposition: attachment; ...`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and `Cache-Control: private, no-store`;
  - is under the transfer semaphore and timeout.
  - Missing object: 404, logged as an integrity error with the bucket and catalog id.
- [ ] `get_concept` gains `attachments: [{path, size, media_type, purged}]` (read from the store, with the pinned changeset's entries laid over it; no URLs).

> **Corrected (issue #1378, 2026-12-02).** What shipped differs from the text above in these ways:
>
> - A snapshot never holds a manifest (it is JSON, not markdown; `DocKind::attachment` and `Derived::of_path`), so `get_concept` and `get_attachment` do not read it from "the snapshot or overlay". They read the `documents` rows under the concept's `.files/` folder and lay the pinned changeset's entries over them: `attachments::download::{manifests_under, manifest_bytes}`. Later tasks that need the manifests of a concept (Task 11's `move_attachment`, Task 16's concept API, Task 14's purge) should use these, not a snapshot. The `kind` column is not consulted: the read needs only the path range (publish, Task 9, sets `kind = 'attachment'` and `revisions.attachment_manifest` on a published manifest).
> - `revision` and `changeset` are mutually exclusive (`Refused`). With `catalog` unset the call resolves one catalog (the changeset's, else the first selected), as `attach` does. A path is written `<concept stem>.files/<filename>` with or without a leading `/`.
> - `Content-Length` is the blob row's `size` (one value for both the row and the object), not a second `head` call; the route has no `Range` support, as the plan lists none. `Content-Disposition` is `attachment; filename*=UTF-8''<percent-encoded name>` only (the `filename*` form is what `presign_get` is given, too); both come from `attachments::download::content_disposition`, shared by the tool and the route.
> - The 401 body for a bad, expired, wrong-purpose or no-longer-authorised token is the one text "the link is invalid, has expired, or no longer grants access" on both routes. The busy answer (503, `Retry-After: 5`) covers a full transfer cap and a timeout before the first byte; the body's mid-stream timeout ends the stream with an error. The transfer slot is held until the body ends.
> - Tests that need presign mode use `Fixture::presigned_memory_bucket` (the `default` row turned into an S3 presign row served by a `MemoryStore` injected with `Buckets::install_for_test`); `Fixture::lose_the_bucket` makes the bucket unavailable.
> - The tool reference states the presign revocation window (Decision 13): access lost stays usable through links already issued until they expire, at most five minutes.
- [ ] Tests:
  - `presign_mode_returns_a_presigned_url`;
  - `proxy_mode_streams_with_safe_headers`;
  - `filesystem_bucket_always_proxies`;
  - `lost_read_access_rejects_a_download_token` (proxy mode only);
  - `presign_checks_access_at_mint` (a user without read access gets no URL);
  - `a_revision_download_returns_the_old_bytes`;
  - `a_staged_attachment_is_downloadable_by_its_changesets_owner`;
  - `purged_is_410_and_tool_error` (the tombstone seeded by `seed_manifest`);
  - `a_proxy_token_for_a_replaced_incarnation_is_410` (mint, `drop_blob`, attach the same bytes again, redeem the old token: 410, never the new incarnation's bytes; the version with a real purge is Task 14's);
  - `get_attachment_refuses_in_a_catalog_that_is_not_ready`;
  - `inline_returns_text_and_refuses_binary`;
  - `get_concept_lists_attachments`;
  - `an_unreachable_bucket_is_unavailable_and_concepts_still_read`.

### Task 11: restructure carries attachments; `move_attachment`

**Files:** modify `src/okf/ops/moves.rs`, `src/okf/ops/delete.rs`, `src/okf/ops/split.rs` (doc only), `src/mcp/restructure.rs`, `src/mcp/attachments.rs`, `src/mcp/reference.rs`.

- [ ] `move_concept` (carrying the paths is Task 7's): relinks inbound links to the moved attachment paths with the existing relink machinery, as it does for the concept.
- [ ] `delete_concept` (deleting the paths is Task 7's): its inbound-link warning covers links to them.
- [ ] `split_concept` leaves attachments with the original concept. Say so in its tool description.
- [ ] `move_attachment(changeset, from, to_concept, filename?)` moves one attachment to another concept's `.files/`, relinking inbound links. It is an attachment op (P3). In a catalog that is not ready, it first runs the readiness check and refuses as `attach` does (P9).
- [ ] Tests:
  - `moving_a_concept_relinks_links_to_its_attachments` (with real ingested attachments; the path carry itself is tested in Task 7);
  - `deleting_a_concept_deletes_its_ingested_attachments` (end to end through the tools, the blob kept for history);
  - `delete_warns_about_links_to_its_attachments`;
  - `move_attachment_relinks`;
  - `move_attachment_refuses_in_a_catalog_that_is_not_ready`;
  - `revert_of_a_move_restores_attachment_paths`.

> **Corrected (issue #1379, 2026-12-02).** Shipped details later tasks rely on:
> - **Relinking** is one pass: `relink::rewrite_links_many(workspace, &[Redirect], moved)` (new; `rewrite_links` is a one-redirect wrapper) applies the concept's redirect and one per carried attachment, reading and writing each markdown file once. `OpOutcome::record_rewrites_many` records one `ReplayOp::Relink` per redirect that changed an `index.md` or `log.md`. Links keep their style (an absolute link stays absolute, a relative one relative).
> - **The replay accepts attachment paths.** A stored `Relink` or `Unlink` could name only a concept (`is_concept`); `replay::replayable_source` now also accepts any path in a `.files` tree, so a `README.md` attachment replays too. Task 13's import and Task 14's purge do not record replay ops and need nothing from this.
> - **`delete_concept` counts links into the attachments** as links into the concept (`StillLinked`, from every markdown file but the concept itself and `log.md` files; a `log.md` link is unlinked, with an `Unlink` op per target). `LinkSource` has no target field, so a refusal names the linking document and line only. The attachments are listed by `attachments_of` and deleted by `delete_attachments`. Only the manifests go: the blob rows and objects stay, since the published manifest's earlier revisions still name them (a `get_attachment` with `revision` still reads).
> - **`ops::move_attachment(workspace, from, to_concept, filename)`** (in `moves.rs`) renames the manifest file untouched and relinks inbound links, with `AttachmentAuthority::Attachment`. It refuses (`Refused`, `InvalidPath` or `NotFound`, before writing) a catalog that is not ready, a source that is not an attachment or is missing, a target that is not a concept or sits in a `.files` tree, a name that is not one segment, the same path, and any existing file at the target (it never replaces). The tool `mcp::attachments::move_attachment` runs `begin` (the `attach` readiness check) and then `write::apply`; it is in `attachments::TOOLS`, so a server without `[attachments]` drops it. `src/mcp/restructure.rs` is now `pub(crate) mod`, for tests.
> - **Tool count is 51** (`mcp::reference` and `mcp::annotations` assert it); `move_attachment` is in `STAGED_DESTRUCTIVE` and has an `OPENINGS` entry. No investigator tool's schema changed, so `contract_tools.json` is unchanged. **Task 14 and later tasks that add a tool bump both assertions again, add the name to `annotations`' class lists and to `OPENINGS`.**
> - `split_concept` writes no attachment path; the attachments stay with the original (the tool description says so; `move_attachment` moves one).

### Task 12: search over attachment text

**Files:** modify `src/mcp/search.rs`, `src/http/api/search.rs`; create `src/store/attachment_search.rs`.

- [ ] `SearchParams.attachments: Option<bool>`. When true, for each selected catalog (store fan-out, `unavailable` as today), run a full-text query and add `SearchResult.attachments: Vec<AttachmentHit>`:
  - the query is `websearch_to_tsquery('simple', $query)` against `attachment_text`, joined to the catalog's current live attachment documents by digest;
  - each hit is `{catalog, catalog_label, path, concept, snippet}`, where `snippet` is `ts_headline` cut to the existing `SNIPPET_LEN`;
  - hits are ordered by `ts_rank` then path, with `limit` applied separately.
- [ ] With `changeset`, the changeset's staged attachments are included and its deletions are excluded.
- [ ] The API search route takes the same flag.
- [ ] Tests:
  - `attachment_text_is_searchable`;
  - `deleted_and_purged_attachments_are_not_found` (the purged case is a `seed_manifest` tombstone plus `drop_blob`, which is what purge leaves; this task does not depend on Task 14);
  - `staged_attachments_are_found_with_their_changeset`;
  - `attachment_hits_are_separate_from_concept_hits`;
  - `an_unreachable_store_is_reported_unavailable`.

> **Corrected (issue #1380, 2026-12-02).** Shipped in `src/store/attachment_search.rs` (`search`, one SQL statement) and `src/mcp/search.rs` (`attachment_hits`, `AttachmentHit`):
> - A hit needs a live manifest the caller reads: a published, non-deleted `kind = 'attachment'` document or, with `changeset`, an entry of that changeset flagged `attachment_manifest` with content (an entry without content hides the published path). The manifest's `sha256` and `incarnation` are read from its JSON by regex, and the incarnation must equal the blob row's, so a tombstone, a purged blob (its text cascades away) and a re-uploaded blob's old manifest never match. Text of a staged upload that no manifest in view names is never returned.
> - The GIN index `attachment_text_tsv` runs first, in a `MATERIALIZED` CTE; `ts_headline` runs after the `LIMIT` (so on at most `limit` rows). The join to the catalog's manifests scans that catalog's `documents` primary-key range and reads `content` only for rows of kind `attachment`; no migration was added.
> - Hits of all catalogs are merged by `ts_rank`, then catalog order, then path, and capped by the call's `limit` (default 20, at most 200) separately from concept hits. `path` and `concept` carry a leading `/`, as concept hits do. A blank query, or `limit: 0`, returns none. The query is read as web-search syntax (`websearch_to_tsquery('simple', ..)`): whole words without stemming, all required unless joined with `or`, `-word` excludes, `"a phrase"` needs the words in order; the public contract says this because concept search matches substrings instead. The tool and `GET /api/v1/search?attachments=true` share `run_with`. `SearchResult.attachments` is left out of the JSON when empty.
> - The tests live in `src/mcp/attachment_search_tests.rs`; `attachment_hits_are_separate_from_concept_hits` and `an_unreachable_store_is_reported_unavailable` are covered by it and by `another_catalogs_text_and_unreachable_catalogs_are_never_returned`.

### Task 13: export and import with real bytes

**Files:** modify `src/store/export.rs`, `src/archive.rs`, `src/store/import.rs`, `src/http/archives.rs`, `src/cli.rs` (export/import), `src/config.rs` (`import_spool_dir`), `Cargo.toml` (`tokio-util` `io-util`; `tempfile` is already a dependency).

- [ ] `ExportFile.content` becomes an enum: `Bytes(&[u8])` or `Reader { size, read: Box<dyn Read + Send> }`.
  > **Corrected (issue #1381, 2026-12-02).** What shipped: `ExportContent<'a>` is `Bytes(&'a [u8])` or `Reader { size, read: Box<dyn Read + Send + 'a> }`, and `ExportFile` is no longer `Copy`. `write_tarball` takes `impl IntoIterator<Item = ExportFile>` (not a slice) and wraps a reader in a size-checking `Exact` that fails the write on a short or long source. Export is `store::export::export_with(db, catalog, out, options, Option<&Buckets>)`; `export(..)` is `export_with(.., None)` and keeps its signature, and `export_through` takes the bucket opener as a closure for tests. A not-ready catalog exports `.files/` documents as ordinary files, as before; `export_with(.., None)` on a ready catalog that holds live attachments is refused (there is no bucket to read them from). The readiness is read in the export's own `REPEATABLE READ` snapshot, with the generation and the rows.
  - Export writes each live attachment at its path with the blob's bytes.
  - The blob is read on the blocking thread through `SyncIoBridge` over `get_stream` with the tar header size from the manifest; a size mismatch fails the export.
  - Purged attachments are written as their tombstone at `<path>.purged.json`.
- [ ] Import:
  - **first, before any bytes are written, validate the archive's attachment paths** (review of PR #1365, round 5), as `write::apply` (Task 7) and publish (Task 9) do for edits: every file under a `.files/` directory, and every `.purged.json` tombstone, must parse as an `AttachmentPath` with a valid `AttachmentName`, and its owning concept must exist in the **resulting** catalog. With `--replace` that is the archive's documents; otherwise it is the existing live documents plus the archive's. Refuse with every orphan named, before preparing anything. Inside the transaction, the same check runs again on the final document set, because `existing_rows` is read there (`src/store/import.rs:214`);
    > **Corrected (issue #1369, 2026-12-01).** `AttachmentName::new` refuses a trailing `.purged.json`, so a tombstone path `<path>.purged.json` is not itself an attachment path: strip the suffix first, then check `AttachmentPath::parse(<path>)`.
  - **attachment entries are spooled to disk, not held in memory** (review of PR #1365, round 7). `read_tarball` (`src/archive.rs:95`, which today `read_to_end`s every entry into `Files`, `:140-153`) gains a spooling mode: an entry under a `.files/` directory that is not a `.purged.json` tombstone is copied with `std::io::copy` into an anonymous temp file (`tempfile::tempfile_in(import_spool_dir)`, default the OS temp dir) and kept as `StoredContent::Spooled { file, len }` instead of bytes. Concept documents and tombstones stay in memory as today. The temp files vanish when dropped, also on a crash, since they are unlinked at creation. `max_import_bytes` still caps the whole archive;
    > **Corrected (issue #1381, 2026-12-02).** No `StoredContent::Spooled` was added (it would have changed `StoredFile` for every caller). `read_tarball(input, max)` is unchanged and still returns `Files`. `read_tarball_spooled(input, max, spool_dir)` returns `SpooledArchive { files, attachments: BTreeMap<String, SpooledFile { file, len }> }`: the concept documents and tombstones in `files`, every other file under a `.files/` folder spooled. `SpooledArchive::into_files()` reads the spooled files back into memory for a caller that has no use for them (a catalog that is not ready). `[config] import_spool_dir` and `Config::spool_dir()` (default `std::env::temp_dir()`) name the directory.
  - **the compressed request body is spooled too** (review of PR #1365, round 9). `src/http/archives.rs:516-523` collects the whole archive with `Bytes::from_request` before `read_tarball`, which would keep an incompressible archive's full size in memory. The import handler instead streams `request.into_body().into_data_stream()` into an anonymous temp file in `import_spool_dir`, counting bytes and answering 413 as soon as the count passes `max_import_bytes` (the route's `DefaultBodyLimit` no longer applies, since nothing buffers), then hands the rewound `File` to `read_tarball` on the blocking thread, which takes `impl Read`. The CLI import already reads from a file and passes it the same way;
    > **Corrected (issue #1381, 2026-12-02).** The 413 threshold is `body_limit(max_import_bytes)` (the cap plus 0.1% and 64 KiB of gzip slack), not the bare `max_import_bytes`: an incompressible archive's gzip body is a little larger than its tar stream, and the old route already allowed that slack. The uncompressed total is still capped at `max_import_bytes` by `read_tarball_spooled`. The refusal is JSON (`{"error": "PayloadTooLarge", ...}`), no longer axum's plain-text rejection. The route has no `DefaultBodyLimit` (it only bounds extractors that buffer).
  - then every spooled attachment goes through `ingest::prepare` with `Source::File(File, len)` (Task 8; no changeset), which streams it through the same 8 MiB-part path as an upload, and the quota is checked against the prepared sizes (distinct digests only), failing before any database write;
    > **Corrected (issue #1376, 2026-12-02).** Call `ingest::prepare(app, &catalog_row, Source::File(file, len), &Target { changeset_id: None, path })`, then in the transaction `ingest::finalize(&mut *tx, &Finalizing { catalog_id, bucket: &bucket, now, published_at: Some(now) }, &prepared)`, then `ingest::cleanup_tmp(&db, &bucket, &prepared)` (open `bucket` with `BucketHandle::open(app, &catalog_row)`). `prepare` removes its own objects when it fails; the already-prepared files of a failed import stay for the sweep.
  - in `store::import::import`'s one catalog transaction (`src/store/import.rs:175-270`), which writes documents and revisions directly with no changeset: `ingest::finalize(.., Some(now))`, so imported blobs are published and counted at once and the sweep never sees them as staged; each attachment's manifest is written as the document at its path, carrying the incarnation `finalize` returned (an archive's manifests carry none; import never trusts one from the archive);
    > **Corrected (issue #1381, 2026-12-02).** The entry point for the routes and the CLI is `attachments::import::import_archive(app, db, catalog, SpooledArchive, &ImportOptions)`; `store::import::import(db, catalog, files, options)` keeps its signature and calls `import_with(db, catalog, files, &mut AttachmentImport, options)`. `ImportOptions` gained no field (about 30 call sites build it literally). `AttachmentImport` carries `ready: Option<bool>` (what the archive was classified under; `None` for a plain `import`, which refuses to write a `.files/` path into a ready catalog), the bucket, the prepared files, the tombstones and the uploader. `AttachmentImport::commit` runs after the catalog lock: it reads `attachments_ready_at` under `FOR KEY SHARE` (a mismatch with `ready` is `Refused`, "the catalog's attachment mode changed during the import; run it again"; the plan's "Conflict" is the existing 409-mapped `Refused`), checks the orphans again on the final document set, checks the quota (published bytes plus distinct new digests), finalizes, and returns the manifest documents, which `import_with` writes with `Derived::of_path(path, None, true)` and `attachment_manifest: true`. Every other document uses `Derived::of_path(path, doc, ready)` with the readiness read under that lock. The CLI builds `App::load` only when attachments are enabled and the archive carries any.
  - **then the quota again, inside that transaction and under the catalog lock** (review of PR #1365, round 4): published bytes already in `attachment_blobs` (a `--replace` import keeps the old revisions, so their blobs stay chargeable) plus the newly imported distinct digests. Over quota rolls the import back. The early check only saves work; this one is the guarantee, as publish's is (Task 9);
  - `<path>.purged.json` files are imported as tombstone manifests at `<path>`, without bytes;
  - after commit, `ingest::cleanup_tmp`. If the import fails, nothing is committed; its intents remain and the sweep (Task 9) removes their objects.
  - The whole-archive cap stays `max_import_bytes`; the docs (Task 17) say to raise it for catalogs with attachments, and that the spool needs that much free disk. Raising it no longer raises memory use.
- [ ] Tests:
  - `export_contains_attachment_bytes_at_their_paths`;
  - `export_of_a_purged_attachment_is_its_tombstone` (the tombstone seeded by `seed_manifest`; this task does not depend on Task 14);
  - `a_live_and_a_purged_attachment_round_trip_together` (a concept with a live `report.txt` and a purged `notes.txt`, the tombstone seeded by `seed_manifest`: export, import, and both come back as they were; an archive holding `x.purged.json` with no tombstone shape is refused by import);
  - `export_import_round_trip_preserves_attachments_and_digests`;
  - `import_over_quota_writes_nothing`;
  - `a_many_text_attachment_import_holds_no_captured_text_in_memory` (200 distinct text attachments of `text_capture_max` each: every `Prepared` has `has_text` and no text field exists to hold it; the text rows arrive in `attachment_text` after commit);
  - `http_import_streams_the_body_to_disk` (the route's in-memory body limit set to 1 MiB, `max_import_bytes` to 64 MiB: a 30 MiB archive of random-byte attachments imports, which `Bytes::from_request` would refuse with 413; and a body past `max_import_bytes` is refused with 413 having spooled no more than the cap plus one chunk);
  - `read_tarball_spools_attachment_entries` (a 20 MiB attachment comes back `Spooled` with the right length and digest; the in-memory `Files` content totals only the concept documents);
  - `a_replace_import_counts_retained_historical_blobs`;
  - `an_archive_with_an_orphan_attachment_is_refused_with_nothing_committed` (`missing.files/report.txt` without `missing.md`: no documents, no blob rows, no objects outside `tmp/`), and the same for an orphan tombstone;
  - `an_import_racing_a_publish_cannot_exceed_the_quota`;
  - `an_import_racing_the_readiness_transition` (deterministic, both orders: a not-ready import of `example.files/notes.txt` prepared before `try_mark_ready` commits is refused with `Conflict` and writes nothing; an import holding its row lock makes `try_mark_ready` wait and then stay not ready (owned here, not by Task 7, since import is built in this task);
  - `two_catalog_imports_with_inverted_lock_keys_do_not_deadlock` (deterministic: catalogs 1 and 2 on one store import the same two digests, chosen so their keys invert under digest order; both commit without a PostgreSQL deadlock error);
  - `a_failed_multi_file_import_commits_nothing_and_its_objects_are_swept` (a fault on the third attachment's finalize);
  - `imported_blobs_are_published_and_survive_the_sweep`;
  - `export_streams_without_holding_a_blob` (a 20 MiB blob with a peak-allocation guard, using the M18 test helper if one exists, else asserting the bridge is used via the fake store's read-chunk counter).
  > **Corrected (issue #1381, 2026-12-02).** What the tests cover, by file: `src/attachments/import_tests.rs` (the import, quota, orphan, tombstone, race, fault and sweep tests, under the names above where they differ only in wording: `an_export_holds_the_bytes_and_a_round_trip_keeps_the_digests`, `an_export_of_a_purged_attachment_is_its_tombstone_bytes`, `a_replace_import_counts_the_blobs_old_revisions_retain`, `two_hundred_text_attachments_import_and_land_in_the_search_table`, `a_tombstone_and_a_live_name_round_trip_without_colliding`, `an_import_holding_the_readiness_row_makes_the_transition_wait_and_fail` plus `a_readiness_change_during_the_import_is_a_conflict_not_a_misread` for the other order); `src/archive.rs` (`read_tarball_spools_attachment_entries` with 20 MiB, hostile names, the cap, the size-checked reader); `src/http/archives.rs` (`http_import_streams_the_body_to_disk` with a 3 MiB incompressible attachment and `http_import_past_the_cap_is_413_...` counting the chunks pulled). Where they differ from the list above: the `an_import_racing_a_publish_cannot_exceed_the_quota` test runs both orders one after the other (each is deterministic under the catalog lock), the inverted-lock-keys test finds its two digests by search and runs the two imports concurrently (it fails on a deadlock, not deterministically on a missing sort), the failed-import fault runs after every file of the import is finalized (not between two of them), and `export_streams_without_holding_a_blob` (the peak-allocation guard or read-chunk counter) is still required and not yet written: it is tracked in issue #1497 (review follow-up, 2026-12-02). `BlobReader` is a lazy `Read` over `SyncIoBridge`, but that shape is not a regression test. The export's `Exact` reader test shows a source of the wrong size fails the write.

### Task 14: owner purge

**Files:** create `src/attachments/purge.rs`; modify `src/mcp/attachments.rs`, `src/mcp/reference.rs`.

- [ ] `purge::purge_in_catalog(app, catalog_row, &Digest, &PurgeArgs) -> Result<PurgeReport, OkfError>` (shared types above; Task 15 adds a `receipt` field to `PurgeArgs`):
  1. in one store transaction, under the catalog lock and then the digest lock (P6): rewrite every `revisions` row and current `documents` row whose manifest names the digest to the `Purged` manifest, and every open changeset entry too; delete the `attachment_blobs` row (its `attachment_text` row cascades); delete every version of `tmp/{id}` for every `attachment_uploads` row in the catalog naming the digest, then those rows (P4). A catalog that has only intents for the digest (no blob row, no manifest) is purged the same way: the content object and the temporary copies are deleted, the report lists no paths, and the receipt is still written. **The purge boundary is the digest known at purge time** (review of PR #1365, round 27). An upload whose intent already named the digest when the purge committed fails at finalize, because its intent is gone (P4 step 3), and must be started again. An upload still streaming then has `sha256` NULL, so its intent is not selected: when its digest is set after the purge commits, it is a new upload of those bytes, like one started afterwards, and it gets a new incarnation. Purging it takes a new request. The tool descriptions and the docs (Task 17) say so; bump the generation and enqueue the durable invalidation in this same transaction, as publish does before its store commit (`src/store/publish.rs:279-344`); delete every version of the content object; commit;
  2. after commit, refresh this replica's state as publish does (`refreshed_if_moved`). A crash before this point is harmless: other replicas and restarts already see the new generation.
  - A failed object delete rolls the whole purge back; the caller sees the error and re-runs it (purge is idempotent). A commit that fails after the delete leaves live manifests without bytes (downloads 404 with an integrity log); re-running the purge completes it. Say so in the tool description.
  - An upload of the same bytes during a purge waits on the digest lock. After the purge it is a new attachment and re-copies its bytes (P6); purging it is a new request.
- [ ] `purge_attachment(catalog, path, sha256)`:
  - catalog owners only (the existing owner check used by catalog admin tools);
  - recorded as `catalog.attachment_purged` with the paths and revisions.
- [ ] Revisions are rewritten in place. This is the one sanctioned history mutation; comment it as such, and make sure no trigger or check refuses it (revisions have none today; verify).
- [ ] Tests:
  - `purge_tombstones_every_revision_and_open_changeset`;
  - `purge_deletes_text_and_blob`;
  - `revert_to_a_purged_revision_restores_the_tombstone`;
  - `purge_is_owner_only`;
  - `a_failed_object_delete_rolls_back_the_purge`;
  - `an_upload_of_the_same_bytes_during_a_purge_is_kept_as_new` (an upload whose intent is created after the purge commits);
  - `an_upload_whose_digest_was_known_at_purge_must_restart` (the intent names the digest before the purge commits: finalize refuses);
  - `an_upload_still_streaming_across_a_purge_is_kept_as_new` (deterministic: preparation pauses before setting `sha256`, the purge commits, preparation resumes and finalizes: the upload stages with a new incarnation, and the purge's report does not list it);
  - `purge_frees_quota`;
  - `a_purge_after_failed_tmp_cleanup_removes_the_temporary_copy` (fault on P4 step 4 after commit, then purge the digest: no version remains under the content key **or** `tmp/{id}`, and the intent row is gone);
  - `a_purge_on_a_versioned_bucket_leaves_no_content_version` (MinIO with versioning: `ListObjectVersions` under the content key is empty);
  - `an_upload_replacing_a_staged_attachment_while_its_digest_is_purged_does_not_deadlock` (deterministic, both interleavings: the upload stages a new digest over an entry naming the purged one; both complete without a PostgreSQL deadlock error, and the entry ends as the new live manifest or a tombstone, never a manifest without a blob);
  - `a_committed_purge_never_leaves_the_old_generation_visible` (fault after commit, before the local refresh: a fresh `CatalogState` load and another replica both see the tombstone);
  - moved here because they need a real purge (Task 9's and Task 10's own versions use `drop_blob`):
    - `a_stale_move_after_purge_and_reupload_publishes_a_tombstone` (deterministic three-way: the move reads the live manifest, the purge commits, a new upload of the same bytes stages and publishes under a new incarnation, then the move publishes: its copy is written as a tombstone, while the new upload stays live);
    - `a_move_racing_a_purge_publishes_a_tombstone` (deterministic: the move reads the live manifest, the purge commits, the move stages and publishes; history and documents hold only tombstones for that digest, and the publish report warns);
    - `a_staged_manifest_whose_blob_was_purged_downloads_as_410` (also when the bytes were re-uploaded since: the stale incarnation does not match);
    - `a_proxy_token_minted_before_purge_and_reupload_is_410` (mint, purge, upload the same bytes again, redeem the old token: 410, never the new incarnation's bytes).

> **Corrected (issue #1382, 2026-12-02).** Shipped in `src/attachments/purge.rs`. Differences from the text above:
> `PurgeArgs.actor` is `&AuditActor` and `PurgeArgs` has `owner: Option<&str>` (see the shared types); the
> account transaction (`lock_people`, owner check, `resolve_actor`) comes first, under `app.publish_lock`, as
> `publish` does, then the store transaction (catalog lock, `changesets::lock_catalog`, digest lock). The
> `purge_attachment` tool checks that `path` has held `sha256` (else `NotFound`), pre-checks ownership, and
> the core checks it again under lock. The object deletes run before the commit, so a failed delete rolls
> everything back. The tests that need a real MinIO (`a_purge_on_a_versioned_bucket_leaves_no_content_version`)
> are covered by the S3 conformance suite's `delete_all_versions` test and the in-memory store's version
> model, not by a purge-level MinIO test. Written in this task, with test seams (`purge::Pause` on the purge side, `ingest::Fault` on the stager side): `an_upload_still_streaming_across_a_purge_is_kept_as_new`; two `replacement_staging_and_a_purge_paused_at_their_locks_both_complete_*` tests (purge first, stager first; each bounded by a timeout, the result a live manifest of the new digest); `a_finalized_intent_whose_tmp_cleanup_failed_is_removed_by_a_purge` (cleanup failure injected through the in-memory store); and `many_intents_are_purged_in_batches_with_their_temporary_objects`. The purge keeps its intent inventory in a transaction-local table (the boundary is the digest known at purge time, kept in the database, never re-queried by digest), and walks manifests, intents and object deletes in keyset batches of 500. Differences in naming: `purge_deletes_text_and_blob` is asserted inside `purge_tombstones_every_revision_and_open_changeset`; `a_committed_purge_never_leaves_the_old_generation_visible` is `a_committed_purge_has_bumped_the_generation_with_the_tombstones` (no fresh-state load); `an_upload_of_the_same_bytes_during_a_purge_is_kept_as_new` is the streaming test. Also renamed: `purge_is_owner_only` is `a_user_who_does_not_own_the_catalog_is_refused_and_nothing_is_written`; `a_failed_object_delete_rolls_back_the_purge` is `a_failed_object_delete_rolls_the_purge_back`; `revert_to_a_purged_revision_restores_the_tombstone` is `reverting_to_a_purged_revision_restores_the_tombstone`; `a_staged_manifest_whose_blob_was_purged_downloads_as_410` is `a_staged_manifest_whose_bytes_were_purged_reads_as_purged`; `a_proxy_token_minted_before_purge_and_reupload_is_410` is `a_download_link_minted_before_a_purge_and_reupload_is_410`. The plan's `a_purge_after_failed_tmp_cleanup...` is `a_finalized_intent_whose_tmp_cleanup_failed_is_removed_by_a_purge`, and `an_upload_replacing...does_not_deadlock` is the two `replacement_staging_and_a_purge_paused_at_their_locks_both_complete_*` tests. (Mapping added by the epic #1368 pre-merge audit.) Genuinely deferred (follow-up #1495): the MinIO versioned-bucket test (the S3 conformance suite's `delete_all_versions` test and the in-memory store's version model cover it) and the two stale-move races (the existing Task 9 and 10 tests cover the stale-incarnation paths with `drop_blob`). Task 15's migration is catalog 0017.

### Task 15: admin purge for legal requests

> **Corrected (issue #1383, 2026-12-02).** What shipped differs from the text below in these ways; the text is otherwise as built.
> - **Route.** `POST /api/v1/attachments/purge` (no `/admin/` prefix: no other route has one, and the area is `src/http/api/attachments.rs`) and `GET /api/v1/attachments/purge/{id}` (a request's progress). Both need an admin key that reaches every catalog whose own user is an admin user (403 otherwise; a provisioner is refused by the provisioner gate); the recording re-checks the user under its lock. The reply is 200 when every step finished, 202 when some are left for `ResumeAdminPurges`.
> - **Files.** The orchestration is `src/attachments/admin_purge.rs` (`start`, `drive`, `resume_open`) and the account-side rows are `src/store/attachment_purges.rs`; the CLI module is `src/cli/attachments_cmd.rs` (a `src/cli/attachments.rs` would clash with `crate::attachments` in `cli.rs`). `okf-mcp attachments` has `purge`, `purge-status <id>` and one more, `purge-resume <id>`, which runs an unfinished request again from where it stopped. `purge::current_digest` and `purge::catalogs_holding` serve path resolution and discovery.
> - **Catalog migration** is `0017_attachment_purge_receipts.sql` (this task's text said 0011; Task 14's correction above moved it to 0017).
> - **Actor.** The request row stores the actor as `actor jsonb` (source, credential id, user id, label, kind, flags; never the client address) so a resumed notice rebuilds the same `AuditActor`.
> - **Mail.** The `AttachmentsPurged` template lists at most 20 paths ("and N more"): a mail is rendered at enqueue time, so its size must not follow a report that lists up to 1000.
> - **Target of a deleted catalog.** A target whose catalog was deleted since discovery stays pending while the deletion's cleanup is still owed (the catalog's registry row or its `store_cleanups` row exists): deleting only marks the catalog, and the removal of its objects and data can keep failing while a bucket is out. Once that cleanup has finished, the target is closed (`purged_at` and `notified_at` set, no audit entry, no mail): its bytes are gone and its owners no longer exist.
> - **Tests** are in `src/attachments/admin_purge_tests.rs`, `src/http/api/attachment_admin_purge_tests.rs` and `src/cli/attachments_cmd.rs`, under names that differ from the list below: `a_digest_purge_tombstones_every_catalog_on_every_store_and_finishes` (by digest), `every_refusal_writes_nothing` and `every_caller_who_may_not_purge_is_refused_and_nothing_is_written` (requires a reason, refuses non-admins and provisioners), `an_admin_purge_needs_no_unlock_while_unlocks_are_required`, `each_catalog_gets_an_account_audit_entry_with_the_reason_and_one_mail_to_its_owner`, `an_unreachable_store_leaves_the_request_open_and_a_resume_finishes_it` (a store down at discovery) and `a_store_that_fails_at_purge_time_is_reported_pending_and_a_resume_finishes_it` (down after discovery; its manifest stays live until the resume), `a_crash_after_the_catalog_committed_is_finished_from_its_receipt_with_one_notice`, `a_repeated_run_purges_and_notifies_nothing_more`, `a_catalog_known_only_through_an_intent_becomes_a_target`, `a_repeat_core_purge_under_one_request_id_returns_the_receipt_and_writes_nothing` (bytes attached again after the commit stay live), `two_runs_of_one_request_at_once_notify_once`, `a_path_request_purges_that_catalogs_digest_only` and `a_path_purge_resumed_after_a_crash_uses_the_recorded_digest`. `a_deleted_target_stays_pending_until_its_object_cleanup_has_run` covers the deleted-catalog target, and `a_resumption_claim_is_a_lease_a_second_claimant_cannot_take` the resumption lease. `a_catalog_known_only_through_an_intent_becomes_a_target` also asserts that no version of the content key or `tmp/{id}` remains. `a_disabled_server_answers_404_and_writes_nothing` covers the routes while `[attachments]` is disabled.

**Files:** create `src/http/api/attachments.rs`, `src/cli/attachments_cmd.rs`, `migrations/accounts/0058_attachment_admin_purges.sql`, `migrations/catalog/0017_attachment_purge_receipts.sql`; modify `src/housekeeping.rs`, `src/attachments/purge.rs`, `src/store/unlocks.rs` (extract `notify_owners` into `src/store/owner_notices.rs` with a new template), `src/mail/` templates.

- [ ] `POST /api/v1/admin/attachments/purge` takes `{reason, catalog?, path?, sha256?}`: either `catalog` and `path`, or `sha256` alone. It is for admin users only, and is refused for provisioners and team-scoped credentials.
  - **Digest across the server:** every catalog on every store is examined through `Stores::all`, `attachment_blobs` and `attachment_uploads`, and each catalog holding the digest in either is purged with `purge_in_catalog`.
  - **Unlock:** no unlock is required (spec Decision 23).
- [ ] **A durable request record bridges the two databases** (review of PR #1365, round 7). The purge commits in a catalog store, while the account audit and owner mail commit in the account database. A crash between them would otherwise lose the notice for good, because a retry finds the catalog through `attachment_blobs`, and purge deletes that row. So:
  1. Before purging anything, insert `attachment_admin_purges (id uuid, actor, reason, sha256 NOT NULL, catalog_id NULL, path NULL, created_at, completed_at NULL)` and one `attachment_admin_purge_stores (purge_id, store, discovered_at NULL)` row per store to search (every store for a digest purge; the catalog's store for a path purge), in one account transaction (review of PR #1365, round 8).
  - **A path request is resolved before the request row is written** (review of PR #1365, round 9): read the current document at `path` in `catalog` (live or purged manifest, else 404), and record its `catalog_id` and `sha256` on the request row, with exactly one `attachment_admin_purge_stores` row (the catalog's store) and its target already inserted, `discovered_at` set. From then on a path request is a digest purge limited to that one catalog, and resumption never reads the path again, so a later replace or move of that path cannot change which bytes are purged. The request row therefore has `sha256` NOT NULL and `catalog_id` NULL only for a digest-wide request.
  1a. Discovery, per pending store (digest-wide requests only): query **both inventories** for the digest, the union of catalogs with an `attachment_blobs` row and catalogs with an `attachment_uploads` row whose `sha256` names it (review of PR #1365, round 26: after a crash between promotion and the staging commit, an intent is the only record of the content object and its temporary copy); in one account transaction, insert one `attachment_admin_purge_targets (purge_id, catalog_id, store, purged_at NULL, notified_at NULL)` row per such catalog (`ON CONFLICT DO NOTHING`) and set `discovered_at`. An unreachable store keeps `discovered_at` NULL.
  2. For each target: `purge_in_catalog` with `PurgeArgs { receipt: Some(purge_id), .. }`, then set `purged_at`. This task adds `pub receipt: Option<Uuid>` to `PurgeArgs`, and Task 14's owner purge passes `None`. **The catalog side is idempotent by request id, not by digest** (review of PR #1365, round 19). Catalog migration 0017 adds `attachment_purge_receipts (purge_id uuid, catalog_id bigint REFERENCES catalog_state ON DELETE CASCADE, report jsonb NOT NULL, created_at timestamptz NOT NULL, PRIMARY KEY (purge_id, catalog_id))`. `purge_in_catalog` takes the catalog advisory lock, then looks for its receipt: if one exists, it returns the stored `PurgeReport` and purges nothing. Otherwise it purges and inserts the receipt in the same store transaction as the tombstone rewrites. A crash between the store commit and `purged_at`, a concurrent resumption, or a repeat therefore never purges again, so bytes re-attached after the first commit stay live, as Task 14's contract requires.
  3. Then, in one account transaction: lock the target `FOR UPDATE`, skip if `notified_at` is set, write the `attachment.admin_purged` account audit, queue the owner mail, and set `notified_at`. Retrying never sends a second notice.
  4. Set `completed_at` only when every store row is discovered **and** every target is notified. A store that was down during discovery therefore keeps the request open.
  - A resumed notice uses the receipt's stored report, so it lists the paths purged by the original run.
  - `Task::ResumeAdminPurges` (housekeeping, every 5 minutes) resumes requests with `completed_at` NULL that are older than 5 minutes and not attempted within the 15-minute lease (`RESUME_LEASE`), twenty a pass, least recently attempted first: it runs discovery for stores still pending, then each target from whichever step it stopped at. Recovery is automatic; the operator never has to re-run a request.
- [ ] Recording and notice:
  - the account audit gets `attachment.admin_purged` per catalog with the reason;
  - the catalog audit gets `catalog.attachment_purged` with the reason;
  - the owners of each affected catalog's team are mailed through the extracted owner-notice helper, with the catalog's label, paths, time and reason.
- [ ] The response and the CLI print the request id, the `PurgeReport` per catalog, and the stores still pending discovery or purge. Pending work is finished by `ResumeAdminPurges`; `okf-mcp attachments purge-status <id>` shows a request's progress.
- [ ] CLI: `okf-mcp attachments purge --reason <text> (--sha256 <hex> | --catalog <name> --path <path>)`.
- [ ] Tests:
  - `admin_purge_by_digest_covers_every_catalog_and_store`;
  - `admin_purge_requires_a_reason`;
  - `admin_purge_refuses_non_admins_and_provisioners`;
  - `admin_purge_needs_no_unlock`;
  - `owners_are_notified_with_the_reason`;
  - `an_unavailable_store_is_reported_and_its_catalogs_untouched` (its target stays pending, and resumption purges it once the store returns);
  - `a_store_down_during_discovery_keeps_the_request_open_until_resumed` (outage during enumeration: no target exists for that store, `completed_at` stays NULL after the reachable targets are notified, and once the store returns `ResumeAdminPurges` discovers, purges and notifies its catalogs, then completes the request);
  - `a_crash_after_the_store_commit_still_audits_and_notifies_once` (fault after `purge_in_catalog` commits, before the account transaction: `ResumeAdminPurges` writes the audit, sends exactly one mail listing the paths, and completes the request);
  - `resuming_a_notified_target_sends_no_second_mail`;
  - `admin_purge_finds_a_catalog_known_only_through_an_intent` (crash after promotion, before the staging commit; a digest-wide admin purge runs before any housekeeping: that catalog becomes a target, and afterwards no version remains under the content key or `tmp/{id}`);
  - `a_resumed_admin_purge_does_not_purge_bytes_reattached_after_its_store_commit` (fault after `purge_in_catalog` commits, before `purged_at`; the same bytes are attached again and published; `ResumeAdminPurges` then runs: the new attachment stays live, the receipt's report is used, and exactly one notice lists the original paths);
  - `two_concurrent_resumptions_purge_once`;
  - `admin_purge_by_path_purges_that_catalogs_digest`;
  - `a_path_purge_resumed_after_a_crash_uses_the_recorded_digest` (crash after the request row is written and before the purge; the path is then re-attached with different bytes; resumption purges the original digest and leaves the new attachment live).

### Task 16: web reader

**Files:** modify `src/http/api/browse.rs`, `src/http/read/js/*.js` (the concept view module), `src/http/read/read.css`, `tests/read_worker/` (page module tests).

- [ ] The concept API response gains `attachments` (as `get_concept`).
- [ ] `GET /api/v1/catalogs/{catalog}/attachments/{*path}` (session or bearer) answers `303` to the presigned URL or the proxy token URL from Task 10, so the reader never handles tokens itself.
- [ ] The reader's concept view:
  - lists attachments (name, size, type, a download link);
  - shows `image/png`, `image/jpeg`, `image/gif` and `image/webp` inline through the same endpoint, never SVG;
  - marks purged attachments as removed.
  - Pico CSS and vanilla JS only, adaptive light/dark, as the existing reader.
- [ ] Add the endpoint to the service worker's never-cache list.
- [ ] Tests:
  - `concept_api_lists_attachments`;
  - `attachment_endpoint_redirects_per_mode`;
  - `attachment_endpoint_checks_read_access`;
  - page-module tests for the list and inline images;
  - `svg_is_never_inlined`.

> **Corrected (issue #1384).** As built (2026-12-02):
> - The concept API needed no change: `GET /api/v1/catalogs/{catalog}/concepts/{*path}` flattens `get_concept`'s result, so `attachments` (`path`, `size`, `media_type`, `purged`; no link, token or digest) was already there from Task 10. `concept_api_lists_attachments` pins it.
> - The route is `attachment` in `src/http/api/browse.rs`. It calls `get_attachment` (so reach, level, unlock and suspension are re-checked on every request, and the link is the tool's: presigned URL or proxy token URL) and answers `303` with `Location`, `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. It answers `404` when `[attachments]` is off; other refusals are `get_attachment`'s mapped statuses (`410` purged, `400` not an attachment path, `404` unreached or missing, `403` suspended, `503` bucket unreachable).
> - The service worker had no never-cache list: `sw.js` caches only `concepts`/`documents` (content) and a few listings (meta), and passes every other `/api/` read through. The route now has an explicit branch that does not call `respondWith`, so the browser follows the redirect itself (an image's target may be another origin).
> - The page modules are `src/http/read/js/attachments.js` (pure: the inline-image allowlist, the route, sizes) and `src/http/read/js/screens/attachments.js` (the section), drawn by `screens/concept.js` between the body and "Linked from". Tests are in `tests/read_worker/attachments.test.mjs`, `sw.test.mjs` and `src/http/api/attachment_reader_tests.rs` (`concept_api_lists_attachments`, `attachment_endpoint_redirects_per_mode`, `attachment_endpoint_checks_read_access`).
> - Inline images load through the reader's CSP (`img-src 'self' data:`), which follows redirects: a proxy bucket's link is on this origin and shows; a presigned link points at the bucket's origin, which the CSP refuses, so the image falls back to a note and the download link. Widening `img-src` per bucket is left out (follow-up).

### Task 17: docs

**Files:** `docs/operations.md`, `docs/reference/tools.md` (via `src/mcp/reference.rs`), the admin API reference, `README.md` if it lists features, `docs/superpowers/specs/2026-12-01-okf-attachments-design.md` (status line).

- [ ] Operations:
  - what attachments are;
  - configuring the default bucket for AWS S3, MinIO, Garage, SeaweedFS and a filesystem directory (placeholder endpoints);
  - `presign` vs `proxy` and when each fits (bucket reachable by agents or not);
  - credential kinds;
  - the S3 backend's 30-second per-call timeout (retries included; a slow uplink fails large parts, `CompleteMultipartUpload` and big copies) and that it does not cover a download's body read (issue #1373);
  - buckets and store placement for segregated customers;
  - quotas and caps;
  - raising `max_import_bytes`;
  - bucket versioning and what purge deletes;
  - what purge cannot reach (backups, downloaded exports) and how backup retention bounds it;
  - the claude.ai code-execution egress note for users.
- [ ] Tools reference: the five new tools, the `search` flag and the `get_concept` field.
- [ ] Admin API reference: the bucket, quota and purge routes (the purge routes are `POST /api/v1/attachments/purge` and `GET /api/v1/attachments/purge/{id}`; the CLI is `okf-mcp attachments purge`, `purge-status` and `purge-resume`; see Task 15's correction), and the `resume_admin_purges` housekeeping task (every 5 minutes), whose metric label is already in `docs/operations.md`'s housekeeping list.
- [ ] Browse API reference: `GET /api/v1/catalogs/{catalog}/attachments/{*path}` (issue #1384): `303` to `get_attachment`'s link, the statuses listed in Task 16's correction, never cached; and the concept route's `attachments` list.

> **Corrected (issue #1385).** The operations material is one `## Attachments` section of `docs/operations.md` (before "Catalog stores"), not scattered notes: what attachments are, enabling them, the `[attachments]` keys, the bucket row and credential references, recipes, presign or proxy, buckets and placement, quotas, export and import, purging, the reader and the known limits. The admin API reference is a new "Buckets and attachment purge API" subsection (the bucket routes, `PUT /api/v1/stores/{store}/bucket` and the two purge routes), plus the quota row under "Catalogs and import/export" and the attachment row under "Browse and search". `docs/reference/tools.md` needed no change: it already matched the tool list. The CLI, audit action, housekeeping, backup, troubleshooting and upgrade tables carry the same facts, and `README.md` lists the five tools, the two transfer routes and the new commands.

### Task 18: end-to-end test and milestone changelog

**Files:** create `tests/attachments.rs`; `changelog/`.

- [ ] `tests/attachments.rs`, against MinIO with two buckets (`default`, `acme`) and two stores:
  1. pin team A's store to bucket `acme`;
  2. create a catalog for each of teams A and B;
  3. for each catalog: `attach` with a real `PUT` via `reqwest`, `attach_inline`, publish, search with `attachments: true`, `get_attachment` in presign mode and in proxy mode (bucket switched to `proxy` by API), download and compare bytes, move the concept, revert, export, import into a new catalog, owner purge;
  4. assert every object of team A's catalog is in bucket `acme` and none in `default`, and the reverse for team B;
  5. admin purge by digest of a file attached in both catalogs: both are tombstoned, both owners are mailed (test mailer), and no version remains in either bucket;
  6. stop MinIO: attachment calls are `AttachmentsUnavailable`, and concept reads and writes keep working.
- [ ] Milestone changelog summarising the epic.

> **Corrected (issue #1386, 2026-12-02).** What shipped, in `tests/attachments.rs` (a module of `tests/it.rs`, one test, `attachments::attachments_work_end_to_end_across_two_buckets_and_survive_a_lost_one`; it returns with a note when `TEST_S3_ENDPOINT` and the key variables are unset, as the S3 backend's tests do):
> - **Buckets.** Two versioned buckets of the shared MinIO with names of this run's own, as the `default` bucket (configuration) and `acme` (`POST /api/v1/buckets`, then `PUT /api/v1/stores/store-a/bucket`). Team A is the personal team of user `alice`, pinned to the store `store-a`; team B is `bob` on `main`. Each team has its catalog and an empty one to import into, so the operator's purge covers four catalogs, not two, and mails four owners.
> - **Proxy mode.** `default` cannot be replaced through `PUT /api/v1/buckets/default` (the configuration owns it), so team A's bucket is switched through the API and team B's by restarting the server with `download = "proxy"`; `public_url` is a fixed placeholder and the test sends each link's path to the server's real address.
> - **Step 6.** MinIO is never stopped. Team A's bucket endpoint is a forwarding proxy (`StoreProxy`) that the test stops, and the server restarts first so nothing is cached. A link is signed without asking the bucket and an inline read comes from the text captured at upload, so the call that meets the outage is the download (503, `AttachmentsUnavailable`) and `attach_inline`; concept reads and writes of team A and the attachment calls of team B carry on.
> - **Keys.** The two owners' keys name their own catalogs: a key granted every catalog reaches other teams' catalogs too.
> - **Known limit kept.** The test asserts the proxy-mode 410 after the operator's purge and that no object version remains in either bucket; it does not assert that an already-issued presigned URL fails (issue #1504).

## Self-review

- **Spec coverage:**
  - Decisions 1-4: Tasks 1, 3, 7 and 11.
  - Decision 5 / P1: Tasks 4 and 8.
  - Decisions 6-7: Tasks 3, 8, 9 (including catalog deletion) and 14.
  - Decisions 8-11: Tasks 5 and 6.
  - Decision 12: Task 2.
  - Decision 13: Tasks 8 and 10.
  - Decisions 14 / P4 and 15: Task 8.
  - Decision 16: Task 10.
  - Decision 17: Task 8.
  - Decision 18: Task 12.
  - Decision 19: Task 16.
  - Decision 20 / P5: Tasks 8 and 9.
  - Decision 21: Tasks 8 and 9.
  - Decision 22: Task 14.
  - Decision 23: Task 15.
  - Decision 24: Task 17.
  - Decision 25: Task 13.
  - Decisions 26-27: Tasks 1, 6, 10 and 18.
  - P2: Task 5. P3: Task 7. P6: Tasks 8, 9 and 14. P7: Task 6. P8: Tasks 4, 5 and 9. P9: Tasks 3, 7 and 9.
  - Spec testing section: Tasks 2, 4-15 and 18.
- **Placeholders:** none. The NFC crate (`unicode-normalization`, Task 1) and the sniffing crate (`infer`, Task 8) are chosen.
- **Test order:** every named test needs only its own task and earlier ones (re-checked after PR #1365 merged).
- **Names:** these are spelled the same throughout:
  - `AttachmentName`, `AttachmentPath`, `Digest`, `Manifest::{Live, Purged}`, `ObjectKey`, `AttachmentStore`, `AttachmentError`, `TmpSweep`, `BodyStream`;
  - `MemoryStore`, `FilesystemStore`, `S3Store`;
  - `BucketName`, `BucketRow`, `BucketBackend`, `DownloadMode`, `Buckets`;
  - `write::apply_staged`, `Staged`, `StoreHook`, `OpFn`, `AttachmentAuthority::{None, Attachment, HistoryRevert}`, `readiness::try_mark_ready`;
  - `ingest::{prepare, finalize, cleanup_tmp, stage, stage_with_fault}`, `Source::{Stream, Bytes, File}`, `Target`, `Finalizing`, `BucketHandle`, `Prepared`, `Finalized`, `StagedAttachment` (signatures: see Task 8's correction);
  - `purge::purge_in_catalog`, `PurgeArgs`, `PurgeReport`;
  - the fixtures `seed_manifest` and `drop_blob`;
  - `Task::PruneAttachments`;
  - the `OkfError` variants `AttachmentTooLarge`, `AttachmentQuotaExceeded`, `AttachmentPurged`, `AttachmentsUnavailable`.
