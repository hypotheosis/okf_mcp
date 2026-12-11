# okf-mcp concept attachments: design

Status: designed 2026-12-01; planned in `docs/superpowers/plans/2026-12-01-okf-mcp-attachments.md`
(planning decisions P1-P9 corrected Decisions 5, 14 and 20 and the component table below;
Decisions 11, 18, 19, 23 and 26 carry dated notes, Decision 19's a known limit);
epic #1368, sub-issues #1369-#1386; documented in `docs/operations.md`
("Attachments") and `docs/reference/tools.md` (issue #1385).

## Goal

People can ask an agent to store supporting files (diagrams, PDFs,
exports, configs, data) with a concept and get them back later. Files are
part of the catalog: staged in changesets, published, in history,
revertible, and in export archives. The bytes live in an object store:
S3 for hosted deployments, and any S3-compatible store (MinIO, Garage,
SeaweedFS) or a local directory for self-hosters.

This epic is done when:

- an agent can attach a file to a concept through a short-lived upload
  URL, or inline for small text files, and publish it with a changeset;
- an agent or the web reader can download an attachment through a
  short-lived URL: an S3 presigned URL where the bucket is reachable, or a
  server-proxied URL where it is not;
- history, revert, move, delete, export and import treat attachments like
  any other file;
- text attachments are searchable through `search` with
  `attachments: true`;
- buckets are registered placement, like stores: a catalog's attachments
  land in its store's bucket, else the default bucket, so a segregated
  customer's bytes share nothing with anyone else's;
- per-file size caps and per-catalog quotas are enforced;
- a catalog owner can purge an attachment from history, and an operator
  admin can purge one (or every copy of a digest) for legal requests.

## Non-goals (v1)

- **Moving a catalog between buckets.** Planned, as moving a catalog
  between stores is. v1 keeps it simple to add (Decision 9).
- **Presigned uploads** (agents writing straight to the bucket). Uploads go
  through the server so it can hash, cap and check every file. A presigned
  upload mode can be added later for very large files.
- **Text extraction from binary formats** (PDF, Office). Only text media
  types are captured. Extraction belongs with the search-backend epic.
- **An external search service** (Meilisearch, Elasticsearch). The basic
  Postgres search here is a stopgap; the captured text is what a later
  service indexes.
- **Ranking attachment hits with concept hits.** They are reported
  separately.
- **A browser upload page.** Agents upload; the web reader only displays
  and downloads.

## Decisions

### Data model

1. **An attachment is a document of kind `attachment`.** Its content is a
   JSON manifest; its bytes live in the object store. It is stored, staged
   and versioned through the existing `documents`, `changeset_entries` and
   `revisions` tables, so changesets, publish, `history`, `revert` and
   catalog stores work unchanged. `documents.kind` gains `attachment`.

   ```json
   {"sha256": "<hex>", "size": 48213, "media_type": "image/png",
    "uploaded_by": "<user id>", "incarnation": "<uuid>"}
   ```

   `incarnation` names the blob row the bytes were staged against (Decision
   6). A live manifest is valid only while its digest's blob row has that
   incarnation: publish writes a stale one as a purged tombstone, and
   downloads of it answer 410, so a reference read before a purge never
   serves the same bytes uploaded again afterwards.

   A purged attachment's manifest is
   `{"purged": true, "sha256": "<hex>", "size": ..., "media_type": ...}`.

2. **A concept owns the attachments in its sibling `.files/` folder.** Existing catalogs start without attachments. A catalog becomes attachment-ready, once and for good, when attachments are enabled and it holds no ordinary file under a `.files/` folder. Until then its `.files/` content stays ordinary documents, and revisions from before readiness are never read as attachments (plan P9).
   `/infra/time-server.md` owns `/infra/time-server.files/<filename>`.
   Ownership is the path; there is no ownership table. Filenames are one
   path segment, NFC-normalized, at most 255 bytes, with no control
   characters or `/`, not ending in `.md` or in `.purged.json` (reserved for
   exported tombstones, Decision 25), and also follow the existing path rules. An
   attachment cannot exist without its concept: staging one for a concept
   that does not exist (in the catalog or the changeset) is refused. The same
   rule is checked again at publish against the merged result, so two
   changesets cannot together publish an attachment whose concept is gone.
   Only attachment operations, concept move and delete, and `revert`
   (restoring content verbatim from history) may write attachment paths.

3. **Links are ordinary document links.** A concept links its own
   attachment relatively (`[diagram](time-server.files/diagram.png)`);
   another concept links it by path
   (`/infra/time-server.files/diagram.png`). Link checking, `cited_by`-style
   reports and `delete_concept`'s inbound-link warning treat attachment
   paths as documents.

4. **`move_concept` and `delete_concept` carry the `.files/` folder.**
   Moving a concept moves its attachments (new manifest documents, same
   blobs). Deleting a concept deletes them (delete revisions; blobs stay
   for history). `split_concept` leaves attachments with the original
   concept; the caller moves any it wants with `move_attachment`.

5. **Blobs are content-addressed per catalog.** Key:
   `{bucket prefix}/catalogs/{catalog id}/sha256/{digest}`, where the id is the
   registry's (unique across stores, never reused; there is no catalog UUID: plan P1). Uploading the
   same bytes twice to one catalog stores them once. There is no
   cross-catalog dedupe, so nobody can probe for another catalog's
   content.

6. **Blob bookkeeping in the catalog's store.**
   `catalog.attachment_blobs (catalog_id, sha256, size, created_at,
   published_at, incarnation)` has one row per distinct blob. `incarnation`
   is a fresh UUID when the row is inserted and is kept when the same bytes
   are uploaded again while it exists; a purge deletes the row, so a later
   upload of those bytes starts a new incarnation. `published_at` is set when
   a publish first references the blob. The quota is the sum of `size` over
   published rows. `catalog.attachment_text (catalog_id, sha256, text,
   tsv)` holds captured text, with a GIN index on `tsv`.

7. **Blobs live as long as any revision references them**, which is for
   the life of the catalog, because revert must be able to restore any
   revision. Purge (Decisions 22 and 23) is the only way to remove a
   published blob before the catalog is deleted. Deleting a catalog deletes
   its objects first, then its blobs, text and bookkeeping rows: the store
   cleanup that drops the catalog's data deletes every object its inventory
   names before the cascading delete, and a bucket outage leaves the
   inventory in place for the next retry (plan Task 9).

### Placement

8. **Buckets are rows, not config.** An account-database `buckets` table
   holds: `name`, `backend` (`s3` | `filesystem`), `bucket`, `region`,
   `endpoint`, `public_endpoint`, `force_path_style`, `download`
   (`presign` | `proxy`), `prefix`, `credential`. No secrets are stored.
   `credential` is a reference, one of:
   - `default-chain`: the standard AWS chain (environment, profile, web
     identity, EKS Pod Identity), as SES uses;
   - `env:<PREFIX>`: `<PREFIX>_ACCESS_KEY_ID` and
     `<PREFIX>_SECRET_ACCESS_KEY` from the environment, for self-hosters
     with several S3-compatible tenants;
   - `secrets-manager:<arn>`: through the store credential code;
   - `assume-role:<role arn>[ <external id>]`: for a customer's bucket in
     the customer's own AWS account.

   A `filesystem` bucket has a root directory in place of the S3 fields,
   and must use `download = proxy` (checked when the row is written and at
   startup). Each bucket gets one lazily built client, cached by name.

9. **A catalog's bucket is recorded at creation and never changes in v1.**
   A store row gains an optional `bucket`; null means the default bucket.
   When a catalog is created, its bucket (its store's bucket, else the
   default) is written to `catalogs.bucket` in the step that records its
   store. Every attachment operation for the catalog uses that bucket.
   Changing a store's bucket affects only catalogs created afterwards.
   Existing catalogs get `catalogs.bucket = 'default'` in the migration
   that adds the column.

   This keeps a future move between buckets simple: object keys hold no
   bucket or store name, blobs are immutable and content-addressed (a copy
   is idempotent, resumable and checkable by digest), `attachment_blobs`
   lists every object a catalog owns, and `catalogs.bucket` is the one
   place that names the bucket. A move will copy keys, switch the column
   (with a dual-read window) and delete the old objects.

10. **One default bucket from config.** `[attachments.default_bucket]`
    takes the same fields as a row and is written to the `buckets` table as
    `default` at startup, as the `main` store is. A deployment that
    configures nothing else uses only this bucket.

    A referenced bucket's location (`backend`, `bucket`, `prefix`, `root`)
    cannot change; its endpoints, region, download mode and credential can
    (plan P7).

11. **Bucket choice is an operator decision.** The CLI and operator API
    get `bucket add | list | show | set | remove` and `store set --bucket`.
    `remove` is refused while a catalog or store references the bucket.
    Provisioner keys cannot choose a bucket (403), as they cannot choose a
    store.

    > **Changed during implementation (2026-12-10):** the commands are plural and
    > the store command is `set-bucket`: `okf-mcp buckets list | show | add | set |
    > remove` and `okf-mcp stores set-bucket <store> <bucket>` (or `--none`), in
    > `src/cli.rs` (`BucketsCommand`, `StoresCommand::SetBucket`). The operator
    > API is `/api/v1/buckets`, `/api/v1/buckets/{name}` and
    > `PUT /api/v1/stores/{store}/bucket` (`src/http/api/buckets.rs`). `remove`
    > answers 409 for `default` or a bucket a catalog or store names, and the
    > bucket routes are not on the provisioner allow-list
    > (`PROVISIONER_ROUTES`, `src/http/api/mod.rs`). Source: plan Task 6 and its
    > note for issue #1374.


### Transfer

12. **Signed, stateless, short-lived tokens.** Format
    `base64url(claims || tag)`, where `claims` is compact JSON including a
    signed `purpose`, and `tag` is HMAC-SHA256 of `claims`. Claims are
    parsed only after the tag verifies. Every failure (malformed, bad tag,
    wrong purpose, expired) is one `TokenRejected`, logged at DEBUG without
    the token. Any replica verifies any token. The key is at least 32 bytes,
    read from `token_signing_key_file`; rotating it invalidates outstanding
    tokens.

    | Purpose | Claims | Lifetime |
    |---|---|---|
    | `upload` | user, catalog, changeset, concept path, filename, declared media type, max bytes, exp | 10 min |
    | `download` | user, catalog, sha256, incarnation, filename, media type, exp | 5 min |

    Proxy redemption answers 410 unless the digest's blob row still has the
    token's incarnation.

13. **Redemption re-checks access.** The upload and download routes look
    up the token's user and check their current access to the catalog
    (including restricted team catalogs). A user who lost access after the
    token was minted is refused. Upload also checks that the changeset is
    still open and owned by that user. A presigned S3 URL (Decision 16) is
    redeemed by the bucket, not the server, so its access check happens
    only when it is minted: a revocation reaches presigned downloads within
    their 5-minute lifetime. Deployments that need immediate revocation use
    `download = proxy`.

14. **Uploads go through the server.**
    1. `attach(changeset, concept, filename, media_type?)` checks write
       access and the open changeset and returns
       `{upload_url, expires_at, max_bytes, command}`, where `command` is a
       ready `curl -T <file> <url>`. The tool description says that if the
       PUT is blocked by a sandbox's network egress (as in a claude.ai
       code-execution sandbox), the user must allow the server's host in
       their settings, and that small text files can use `attach_inline`.
    2. `PUT /attachments/upload/{token}` refuses a declared
       `Content-Length` over the cap with 413 before reading, streams the
       body through a SHA-256 hasher into a temporary object
       (`{prefix}/tmp/{uuid}`), and refuses with 413 if an undeclared body
       passes the cap.
    3. The server checks the quota (published bytes plus this blob, unless
       it is already counted), moves the temporary object to its
       content-addressed key (or drops it if that key exists; crash-safe
       through an upload intent row, plan P4), records the
       blob, captures text (Decision 17), runs the secret scan on captured
       text, and stages the manifest in the changeset. Response:
       `201 {"path", "sha256", "size"}`.

15. **Inline upload for small text.** `attach_inline(changeset, concept,
    filename, text | base64, media_type?)` takes at most `inline_max`
    decoded bytes (default 256 KiB) and runs step 3 directly.

16. **Downloads: presign or proxy, per bucket.**
    `get_attachment(path, revision?)` returns the manifest and a
    `download_url`:
    - `presign`: an S3 presigned GET (5 minutes) against the bucket's
      `public_endpoint` (else `endpoint`), with
      `response-content-disposition: attachment`. Access is checked at
      minting only (Decision 13);
    - `proxy`: `GET /attachments/download/{token}`, streamed from the
      bucket with `Content-Disposition: attachment`,
      `X-Content-Type-Options: nosniff`, and
      `Content-Security-Policy: default-src 'none'; sandbox`.

    `get_attachment(..., inline: true)` returns the text directly for a
    text attachment of at most `inline_max` bytes, for agents that cannot
    reach URLs. A purged attachment returns `Purged` (410 on the routes).
    `get_concept` lists a concept's attachments (path, size, media type)
    and mints no URLs.

17. **Text capture.** At staging, if the sniffed type is text (`text/*`,
    JSON, YAML, TOML, CSV, XML, markdown), the body is valid UTF-8 and it is
    at most `text_capture_max` (default 1 MiB), the text is stored in
    `attachment_text`, once per blob. The declared media type is kept in
    the manifest; sniffing decides only capture. Captured text passes the
    same secret scan as concept content, and a hit refuses the upload
    (`SecretDetected`). Binary files are not scanned, and the tool
    description says so.

18. **Search.** `search` gains `attachments: bool` (default false). When
    true, each selected catalog's store also runs a Postgres full-text
    query over `attachment_text` joined to the catalog's current
    attachments, and the result gains an `attachments` list (path, title of
    owning concept, snippet), separate from concept hits and ordered by
    `ts_rank`, then path. With a `changeset`, staged attachments are
    included.

    > **Changed during implementation (2026-12-10):** hits are ordered by
    > `ts_rank`, then catalog order, then path. Each catalog's query sorts by rank
    > then path (`src/store/attachment_search.rs`); the merge across catalogs adds
    > the catalog order (`attachment_hits`, `src/mcp/search.rs`). The query text
    > is read with `websearch_to_tsquery('simple', ..)`. Source: plan note for
    > issue #1380.


19. **The web reader** lists a concept's attachments with download links
    (session auth; the bucket's presign or proxy path) and shows images
    inline through the proxy headers above.

    > **Known limit (2026-12-10), tracked in #1490:** images show inline only for
    > proxy buckets. For a presign bucket the download route redirects to the
    > bucket's origin, which the reader's content security policy refuses, so the
    > reader shows a note and the download link. Download links work in both
    > modes.


20. **Streaming and limits.** Upload and download bodies are streamed and
    never buffered whole (the M18 bounded-memory rules). The routes have
    their own concurrency cap and timeout (default 5 minutes) and drain at
    shutdown like other long requests. Orphaned blobs (a staged upload whose
    changeset was discarded, or a failed request's temporary object) are
    removed by a housekeeping job: unpublished `attachment_blobs` rows older
    than 24 hours that no open changeset references, and upload intents
    older than 24 hours with their `tmp/` objects (plan P4, P5).

21. **Quotas and caps.** `max_file_size` (default 50 MiB) and
    `default_catalog_quota` (default 1 GiB) come from config;
    `okf-mcp catalog quota <catalog> <size>` and the operator API override
    the quota per catalog. Quota counts each published blob once. Staging
    checks the quota early; `publish` checks it again inside its
    transaction, so two changesets that each fit cannot together exceed it.

### Purge

22. **Content objects are guarded by a per-digest lock** (plan P6).
    Every step that creates, relies on or deletes a content object holds a
    per-(catalog, digest) advisory lock on the catalog's store while it does
    so, and re-checks references under it; temporary upload objects are
    deleted with every version once their upload commits.

    **Owner purge.** `purge_attachment(catalog, path, sha256)`, catalog
    owners only. It deletes the blob (every object version, when the
    bucket has versioning), its `attachment_text` row and its
    `attachment_blobs` row, and rewrites every revision and current
    document whose manifest names that digest into a purged tombstone. It
    takes no changeset: it applies immediately, since its point is removal
    from history. It is recorded in the catalog audit log. Reverting to a
    purged revision restores the tombstone.

23. **Admin purge for legal requests.** `POST /api/v1/admin/attachments/purge`
    and `okf-mcp attachment purge`, admin only, targeting either
    `(catalog, path)` or a `sha256` across every catalog on the server. A
    `reason` (such as a legal reference) is required. The effect is the
    owner purge's in each affected catalog. It is recorded in the account
    audit log and each affected catalog's audit log, and returns a report
    of every catalog, path and revision tombstoned. It reads no customer
    content, so it needs no unlock under unlock-before-access. The owners
    of each affected team are notified as they are for unlocks: catalog,
    path, time, and the reason.

    > **Changed during implementation (2026-12-10):** the route and the commands
    > are not under `admin`. The route is `POST /api/v1/attachments/purge`, with
    > `GET /api/v1/attachments/purge/{id}` for a request's progress
    > (`src/http/api/attachments.rs`); the CLI is `okf-mcp attachments purge |
    > purge-status <id> | purge-resume <id>` (`src/cli.rs`, `AttachmentsCommand`).
    > The caller must still be an admin: an admin key that reaches every catalog,
    > whose own user is an admin user (403 otherwise). The reply is 200 when every
    > step finished and 202 when some are left for housekeeping or `purge-resume`;
    > a body naming neither or both of `sha256` and `catalog` with `path`, or
    > a malformed digest, answers 400 (PR #1549), and a missing or empty reason
    > or an unknown field answers 422. After a purge, ingest refuses the
    > same bytes in that catalog for `DOWNLOAD_LIFETIME` plus 60 seconds
    > (`PURGE_REUPLOAD_HOLD`, `src/attachments/purge_hold.rs`; issue #1504, PR
    > #1552), because a presigned link issued before the purge stays valid until
    > it expires. Source: plan note for issue #1383.


24. **What purge cannot reach.** Export archives already downloaded, and
    database or bucket backups. `docs/operations.md` says so and tells
    operators how backup retention bounds that window.

### Export and import

25. **Archives hold real bytes.** Export writes each attachment's bytes at
    its path (`infra/time-server.files/diagram.png`), so an archive
    unpacks into a browsable tree. A purged attachment is exported as its
    tombstone manifest at `<path>.purged.json`. Import hashes each file
    under a `.files/` folder, uploads the blob to the catalog's bucket,
    captures text and writes the manifest; import counts against the
    quota and fails cleanly when it would exceed it.

### Errors and availability

26. **`AttachmentError`** (thiserror): `TooLarge`, `QuotaExceeded { used,
    quota }`, `InvalidName`, `NotFound`, `Purged`, `ChangesetClosed`,
    `SecretDetected`, `Unavailable { bucket }`. Tools map them to the
    existing MCP error shape; routes return 401 for any token failure (one
    body), 403, 404, 410, 413, 503. Object store errors are logged with the
    bucket name, never credentials, and surface as `Unavailable`.

    > **Changed during implementation (2026-12-10):** there is no single
    > `AttachmentError` with these variants. `AttachmentError`
    > (`src/attachments/store.rs`) is the object-store backend's error:
    > `TooLarge { max }`, `NotFound` and `Unavailable(String)`; its `into_okf`
    > turns `TooLarge` into `OkfError::AttachmentTooLarge` and the other two into
    > `OkfError::AttachmentsUnavailable`. The errors callers see are `OkfError`
    > variants (`src/error.rs`): `AttachmentTooLarge` and `AttachmentQuotaExceeded
    > { used, quota }` (413), `AttachmentPurged { path }` (410),
    > `AttachmentsUnavailable` (503, never naming the bucket), the existing
    > `SecretDetected`, `NotFound`, and `InvalidPath` for an invalid name. A
    > changeset that was published or discarded is `OkfError::Refused` (409). There
    > are no `InvalidName`, `ChangesetClosed` or `Purged` variants. Source: plan
    > notes for issues #1369, #1372 and #1376.


27. **A bucket outage affects only attachments.** Readiness does not
    depend on any bucket. Concept reads and writes continue; attachment
    calls for catalogs in an unreachable bucket fail with `Unavailable`
    (503 on the routes). With `[attachments] enabled = false` the tools are
    not listed and the routes answer 404.

## Components

| Unit | Responsibility |
|---|---|
| `attachments::token` | Mint and verify upload and download tokens (port of the signed-token design). |
| `attachments::store` | `AttachmentStore` trait (`put_stream`, `promote`, `head`, `get_stream`, `delete_all_versions`, `presign_get`) over `aws-sdk-s3` and an in-house filesystem backend (plan P2); an in-memory fake for tests. |
| `attachments::buckets` | Bucket rows, credential resolution, the per-bucket client cache, the default-bucket seed. |
| `attachments::manifest` | Manifest and tombstone types, filename validation, `.files/` path rules. |
| `attachments::ingest` | The staging pipeline shared by upload, inline and import: hash, quota, text capture and secret scan outside any transaction; then promote and stage in one transaction that holds the catalog row and the upload's intent, so catalog deletion never strands an object. |
| `attachments::purge` | Owner and admin purge. |
| `http::attachments` | Upload and download routes. |
| `mcp::attachments` | `attach`, `attach_inline`, `get_attachment`, `move_attachment`, `purge_attachment`; the `search` and `get_concept` additions. |
| Migrations | Account: `buckets`, `stores.bucket`, `catalogs.bucket`, `catalogs.attachment_quota`. Catalog: `kind` gains `attachment`, `attachment_blobs`, `attachment_text`. |

## Configuration

```toml
[attachments]
enabled = true
max_file_size = "50MiB"
default_catalog_quota = "1GiB"
inline_max = "256KiB"
text_capture_max = "1MiB"
token_signing_key_file = "/run/secrets/attachment-signing-key"

[attachments.default_bucket]
backend = "s3"                 # or "filesystem" (with `root`)
bucket = "okf-attachments"
region = "us-east-1"
endpoint = ""                  # set for MinIO, Garage, SeaweedFS
public_endpoint = ""           # presign host when it differs from endpoint
force_path_style = false
download = "presign"           # or "proxy"
prefix = ""
credential = "default-chain"
```

## Testing

- Token properties (hegel): round-trip before expiry, any byte change
  rejected, rejected at and after expiry, wrong purpose rejected, wrong key
  rejected, rejection never logs the token.
- Filename and path validation; quota arithmetic; text-capture decisions.
- Tool and route tests against the in-memory `AttachmentStore`: upload,
  inline, oversize (declared and streamed), quota, secret refusal, closed
  changeset, revoked access at redemption, download in both modes, purged
  410.
- Publish, revert, move, delete, purge, export and import across the
  existing two-store test matrix **and two buckets**, asserting that each
  catalog's objects land only in its recorded bucket.
- Search with `attachments: true`, including staged attachments.
- Admin purge by digest across catalogs: tombstones, audit entries, owner
  notifications.
- One integration job against a MinIO container: presign and proxy end to
  end, versioned-bucket purge.

## Open questions

- **Silent legal purge.** Admin purge always notifies team owners. Some
  legal orders forbid notifying the subject. Whether to allow an
  admin-only suppression (itself audited) is a policy decision, deferred.
