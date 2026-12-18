# OKF MCP server: design

- **Date:** 2026-10-26; storage redesigned 2026-11-02 (see "Revision: Postgres storage")
- **Status:** approved design. M1 (core library), M2 (analysis), M3 (storage), M4
  (read-only server), M5 (writes), M6 (restructuring), M7 (deployment) and M8 (changeset
  handles) are delivered. See "Milestones"
- **Catalog concept:** `/projects/okf-mcp-server.md` in `pg_knowledge_catalog`
- **Replaces:** `tools/okf.py` in every OKF catalog (how the existing git catalogs hand
  over to the server is decided once the server is complete)

## Goal

A shared HTTP MCP server, running on the home k8s cluster, that gives any agent harness
that speaks HTTP MCP, including ones with no filesystem and no git, a full read-write
interface to one or more OKF knowledge catalogs. It enforces the catalog rules
(server-clock timestamps, byte-preserving frontmatter edits, secret rejection, lint
before publish) instead of relying on agents following instructions.

Catalogs live in Postgres. The server never runs git and knows nothing about forges.
An existing OKF catalog (a git checkout, from any forge) comes in through import, and
any catalog goes out as a tarball through export.

## Revision: Postgres storage (2026-11-02)

The first version of this design kept each catalog as a git clone on a PVC, with one
worktree per MCP session, `pull --rebase` on publish, forge credentials and a Forgejo
webhook. Before M3 was planned, pgrace replaced that with Postgres storage:

- Adding or removing a catalog was a ConfigMap edit, a Secret, key changes and a
  restart. Now a catalog is a row, created and imported with one command.
- Catalogs may come from repositories on any forge, so nothing in the server may be
  forge-specific. With no git at runtime there are no credentials, clones or webhooks.
- Concurrency comes from transactions and per-document revisions instead of rebases;
  history is a revisions table instead of `git log` (the same shape as pr-review-bot's
  knowledge bundles, which store OKF concepts in Postgres).
- Export is an authenticated route that builds a tarball on request. There is no
  automated mirror to git.

What did not change: HTTP transport, bearer keys, catalog selection, the existing tools
(this revision adds `history`, `revert`, `adopt_changeset` and an `admin` access level), the
write rules, the time rules, and everything M1 and M2 built. Documents are stored as
their exact text, so `okf::doc`'s byte-preserving edits, the snapshot and every analysis
work unchanged over an in-memory workspace loaded from the database.

## Revision: changeset handles (2026-11-03)

M5 named each changeset by (catalog, key, label), with the label coming from the
connection (`X-OKF-Changeset`, `?changeset=`, else `default`). That made the
client responsible for a value that had to be stable within a session and distinct
between sessions. Two sessions sending the same label silently shared drafts, and
no client setting gave each Claude Code session its own value without a helper
script. pgrace replaced it for M8 ([plan](../plans/2026-11-03-okf-mcp-m8-changeset-handles.md)):

- `open_changeset` returns a random handle. Every write tool, `publish`, `discard`,
  `revert` and `pending_changes` takes it as a required `changeset` argument, and the
  read tools take it optionally to read through the drafts.
- A changeset can be used by the key that opened it, on any connection, and by an
  `admin` key that reaches its catalog. `list_changesets` replaces `stranded_sessions`
  and `adopt_changeset`.
- The label header, the query parameter and the `label` column go.

## Decisions

| Question | Decision |
|---|---|
| Where it runs | One shared service on the k3s cluster (`kubectl --context default`), deployed by Argo CD |
| Transport | MCP streamable HTTP via `rmcp` 3.8, mounted in an `axum` 0.8 router, stateful sessions |
| Storage | Postgres (a CNPG cluster), via `sqlx` with embedded migrations. Postgres is the source of truth |
| Document form | Each file's exact text; type, title, status and tags are derived columns. Nothing is re-rendered |
| Auth | Bearer API keys stored as SHA-256 hashes in the database; per-key catalog grants and `read`/`write`/`admin` access, each level including the ones before it and always limited to the key's granted catalogs; an MCP session answers only the key that opened it |
| Scope | Full read-write: every `okf.py` command plus content editing, search and concept retrieval |
| Implementation | Port everything to Rust. No Python at runtime |
| Write grouping | Changesets named by a handle the server issues: `open_changeset` returns a random one, and every write, `publish`, `discard`, `revert` and `pending_changes` passes it back as a required `changeset` argument (a write never opens one by itself). A key may hold several open at once; each is kept in the database until published or discarded; explicit `publish`. The handle works on any connection of its key, and for an `admin` key that reaches its catalog |
| Concurrency | Publishes to a catalog are serialized by a per-catalog lock; each checks its documents' base revisions, replays bookkeeping edits of `log.md` and `index.md` onto the current text, and re-checks links into deleted or moved paths |
| Getting data in and out | Import from an OKF directory or tarball; export as a tarball through an authenticated route. No git anywhere in the server |
| Administration | `okf-mcp` subcommands against the database (`migrate`, `catalog`, `key`, `import`, `export`), plus the HTTP import and export routes |

## Catalog selection

Every tool resolves the catalogs it acts on in this order, stopping at the first that is set:

1. The tool call's `catalog` argument (`catalogs`, a list, for `search`).
2. The connection: the `X-OKF-Catalogs: pg,work` header, or the `?catalogs=pg,work` query
   parameter on the MCP URL. `mcp.json` sets either; Claude Code expands `${OKF_CATALOGS}`
   there, which covers "env var in the harness". The first name is the default write
   target; the whole list is the read set.
3. The API key's `default_catalog`.
4. The server's `default_catalog`.

Every step is limited to the key's granted catalogs. Naming a catalog the key can't reach,
or one that doesn't exist, is an error. Catalogs are never silently dropped. Write
tools act on exactly one catalog: the explicit `catalog` argument, or the default write
target.

Example `mcp.json` entry:

```json
{
  "mcpServers": {
    "okf": {
      "type": "http",
      "url": "https://okf-mcp.example/mcp",
      "headers": {
        "Authorization": "Bearer ${OKF_MCP_KEY}",
        "X-OKF-Catalogs": "${OKF_CATALOGS:-pg}"
      }
    }
  }
}
```

The hostname is illustrative; the real one is chosen at deployment.

## Architecture

### Process and routes

One binary, `okf-mcp`, on tokio with an axum router:

| Route | Access | Purpose |
|---|---|---|
| `POST/GET/DELETE /mcp` | any key | rmcp `StreamableHttpService`: stateful (`Mcp-Session-Id`) for a client on a protocol version before `2026-07-28`, stateless for one on `2026-07-28` (see "Questions M5 answered"). Each `Mcp-Session-Id` is bound to the key whose request opened it; a request naming it with another key, or naming a session with no binding (idle past `session_idle_timeout`, or never issued), gets 404, rmcp's answer for an unknown session |
| `GET /catalogs/{name}/export` | `read` on the catalog | The catalog as `application/gzip` with `Content-Disposition: attachment; filename="<name>.tar.gz"`, built in memory on request from the published documents |
| `POST /catalogs/{name}/import[?replace=true]` | `admin` on the catalog | Replaces or fills an existing catalog from an uploaded `.tar.gz` (see "Import") and answers with the import report once the new snapshot is swapped in. The key is checked before the body is read; then the tarball is read and checked (400 with every problem), then the catalog is looked up (404), so a key granted every catalog that posts a bad archive to an unknown one gets 400. A non-empty catalog without `?replace=true` is 409, its message naming `?replace=true`. A body over `max_import_bytes` plus 0.1% and 64 KiB of gzip slack is 413, axum's plain-text rejection rather than the error JSON. Creating and deleting catalogs is subcommand-only |
| `GET /healthz` | none | Liveness and readiness: `{"database": "ok"\|"unreachable", "catalogs": <count>}` (a count, no names: it needs no key), 200 while the database answers within 2 seconds (a pool connection included), else 503; plus `clock`, the last clock check (see "Time"), which does not affect the status |

`tower` middleware: request tracing, timeouts, and the auth layer on every route but
`/healthz`. `/mcp` also has the session binding, inside the auth layer. rmcp's DNS-rebinding check (`allowed_hosts`, which defaults to localhost
only) is configured from `allowed_hosts` in the config, so the server works behind the
ingress.

`tower-http` traces every request (one `info` line each, by default). `/healthz` and the
export have a 120-second timeout (`timeout_layer()`), answered with 503. The import is
not behind it: only reading and checking its upload is bounded by the same 120 seconds,
answered with 503 and `{"error": "Timeout", "message": ...}` with nothing imported; the
import and the snapshot refresh after it have no deadline, so a committed import is never
answered with a timeout (a retry would get 409). `/mcp` has no timeout: its `GET` is a
long-lived event stream, bounded by rmcp's keep-alive and `session_idle_timeout`, and
every M4 tool reads an in-memory snapshot. SIGINT or SIGTERM cancels one token that ends rmcp's
sessions, the poll loop and the listener.

Subcommands:

| Subcommand | Does |
|---|---|
| `serve [--listen ADDR]` (default) | Runs migrations, loads snapshots, starts the poll loop, serves HTTP (`--listen`, or `OKF_MCP_LISTEN`, overrides `listen`) |
| `migrate` | Runs migrations and exits |
| `catalog create NAME [--description D]`, `catalog list`, `catalog delete NAME [--force]` | Manage catalogs. Delete refuses while the catalog has a non-empty open changeset, unless `--force`; it then removes the catalog's documents, revisions, changesets and grants (cascading foreign keys) |
| `import NAME PATH [--replace]` | Imports a directory or `.tar.gz` into a catalog (see "Import") |
| `export NAME OUT.tar.gz` | Writes the export tarball |
| `key create ID --access read\|write\|admin --catalogs pg,work\|--all [--default pg] [--actor A]` | Generates a random key, stores its SHA-256, prints the key once |
| `key list`, `key revoke ID`, `key grant ID CATALOG`, `key ungrant ID CATALOG` | Manage keys (`grant` and `ungrant` refuse a key created with `--all`) |

Every subcommand that touches the database applies the embedded migrations first
(idempotent); `migrate` exists for deploy hooks that want them as a separate step.

The subcommands talk to the database directly (`DATABASE_URL`), so in the cluster they
run with `kubectl exec`. They need no API key: database access is the authority.

### Configuration

A TOML file (k8s ConfigMap), overridable with `clap` flags and environment variables:

```toml
listen = "0.0.0.0:8080"
allowed_hosts = ["okf-mcp.example"]
default_catalog = "pg"
session_idle_timeout = "2h"
time_server = "time.example.com"
poll_interval = "10s"
max_import_bytes = "64MiB"   # uncompressed total of an import
concept_outline_chars = 20000 # get_concept outlines a longer body
```

Each milestone reads only its own fields (M3: `max_import_bytes`; M4: the rest except
`time_server`; M7: `time_server`, optional: without it there is no clock check); unknown
keys are ignored, so one file serves every version. A zero `poll_interval` or
`session_idle_timeout`, an empty `allowed_hosts` (which rmcp would read as "accept any
host") or a blank entry in it, or a `time_server` that is blank or has surrounding
whitespace, is refused at load.

Catalogs and keys are not in the config; they are rows. The only secret is
`DATABASE_URL`, from an environment variable backed by a k8s Secret (CNPG generates
it). Raw API keys are never stored or logged; incoming keys are hashed and looked up by
hash. A timing difference in the lookup can at most hint at how a guess's *hash*
compares with stored hashes, which does not help recover a key (SHA-256 is
preimage-resistant, and `std`'s `HashMap` hasher is randomly keyed), so there is no
constant-time scan.

TLS to Postgres is turned on by the environment, as for libpq: `PGSSLMODE=verify-full`
and `PGSSLROOTCERT` (a file with the database's CA certificate). sqlx reads them beneath
the URL, so the URL needs no `sslmode`, and must not name one: a URL's `sslmode` or
`sslrootcert` overrides the environment's. The image's sqlx uses rustls.

### Storage

One Postgres database. Migrations live in `migrations/` and are embedded with
`sqlx::migrate!`.

| Table | Holds |
|---|---|
| `catalogs` | `id`, `name` (unique, `[a-z0-9-]+`), `description`, `generation` (bumped by every publish and import), `created_at` |
| `documents` | One row per file: `catalog_id`, `path` (catalog-relative, `/`-separated), `content` (`bytea`, the file's exact bytes), `executable` (the file's execute bit, so scripts round-trip), `revision` (+1 per change, never reused for a path), `deleted_at` (a tombstone: a deleted document keeps its row, so a path created again continues its revision numbering), `updated_at`, `updated_by`; derived `kind`, `concept_type`, `title`, `status`, `tags`. Primary key `(catalog_id, path)` |
| `revisions` | Append-only history: `catalog_id`, `path`, `revision`, `op` (`create`, `update`, `delete`, `import`), `content` (NULL for a delete), `actor`, `changeset_id`, `message`, `created_at` |
| `changesets` | `id` (internal: entries, revisions and the overlay cache refer to it), `handle` (unique, `gen_random_uuid()::text`: what clients see), `catalog_id`, `key_id`, `actor`, `state` (`open`, `published`, `discarded`), `version` (bumped by every change to it or its entries; overlay caches key on it), `created_at`, `updated_at` |
| `changeset_entries` | Per changed path: `changeset_id`, `path`, `base_revision` (NULL for a path with no live document), `content` (NULL for a delete), `replay` (the entry's listing and log operations, JSON, while every change to the entry came from one; NULL once any other edit touches it) |
| `api_keys` | `id`, `sha256`, `access`, `all_catalogs`, `default_catalog_id` (references `catalogs`; cleared when that catalog is deleted, or when the key loses its grant), `actor`, `created_at`, `revoked_at` |
| `key_catalogs` | `(key_id, catalog_id)` grants |
| `server_state` | One row: `admin_generation`, bumped by every `catalog` and `key` subcommand |

Constraints the design relies on: `revisions` is unique on `(catalog_id, path,
revision)`; `changesets.handle` is unique (`changesets_handle_key`), so a handle names
one changeset; `api_keys.sha256` is unique and indexed. Every table that refers to a catalog
does so with `ON DELETE CASCADE`.

**Lock order.** Every transaction that writes changesets or entries takes the catalog
row `FOR KEY SHARE` first, then the changeset row (the `UPDATE` that bumps `version`),
then entries. `catalog delete` takes the catalog's advisory publish lock
(`catalogs::lock`), then the catalog row `FOR UPDATE`, then the open changesets in id
order; publish (M5 Task 10) takes the in-process mutex, the same advisory lock, then the
catalog row and the changeset. Plain writes never take the advisory lock, so no order is
reversed: writes and deletes wait for each other instead of deadlocking; a write that
waited finds the catalog gone and writes nothing. The 24-hour prune takes no catalog lock
and skips changesets other transactions hold (`SKIP LOCKED`). Deleting a key sets its
changesets' `key_id` to NULL without touching the catalog row; writes never change
`key_id`, so this forms no cycle either. A deadlock or
serialization failure Postgres still reports (`40P01`, `40001`) is the `Busy` error,
which says to retry.

Every file of a catalog is a document: concepts, `index.md`, `log.md`, `AGENTS.md`, and
non-markdown files such as `tools/okf.py`. Content is stored as bytes (`bytea`, since
Postgres `text` cannot hold NUL), so any file round-trips exactly. A file that is valid
UTF-8 is text (NUL bytes included: content is `bytea`): it is loaded into the snapshot,
scanned for secrets and, for markdown, analyzed. Any other file (an image, say) is
stored and exported but not analyzed, as `okf.py`'s secret walk skips files it can't
read; a markdown file that is not text is an import error. The derived columns are
recomputed from the content on every write, so they can never disagree with it.

### In-memory snapshot

> **Superseded in part (milestone 18, issue #695).** A catalog's snapshot is no
> longer built for every catalog at start-up and held for the life of the process.
> Snapshots live in a bounded, weighted cache (`catalog_cache_bytes`), load on first
> use, and are checked against the catalog directory row on every use; overlays have
> a byte budget (`overlay_cache_bytes`). Read
> `docs/superpowers/specs/2026-11-18-okf-bounded-memory-design.md` (decisions 2 to 6)
> for what ships; the description below is the shape of a snapshot, which is unchanged.

Each catalog holds an `RwLock<Arc<Snapshot>>` built from its `documents` rows. A
snapshot holds every document's parsed frontmatter, body, headings and anchors, the
link graph (outbound and inbound), the search fields, the secret findings and, built
lazily once, the unlinked-mention matcher. It is rebuilt off the reactor
(`spawn_blocking`, `rayon` across documents) after each publish or import, and swapped
in atomically. Readers clone the `Arc` and never wait on the database.

The snapshot is built through M1's `Workspace` trait over the rows held in memory, so
`Snapshot::build` and every analysis are unchanged. The in-memory workspace, test-only
in M2, becomes production code. It holds every file's bytes and execute bit, so a link
to a non-text file resolves, reading such a file as text fails as it does on disk, and
a write through the workspace keeps an existing file's execute bit (a new file is not
executable).

A read that names a changeset (`changeset`, its handle; see "Write grouping") reads that
changeset's catalog through an overlay: the published workspace with the changeset's
entries applied, and a full snapshot of it, built on a blocking thread and cached per
changeset while the changeset's `version` and the catalog's `generation` are unchanged.
Every other catalog the read selects is read published, and so is every read without
`changeset`, so an agent sees pending edits only when it asks, and only in changesets
its key may use. `history` and
`list_catalogs` report the published state. Each cached overlay pins a copy of the workspace, a snapshot
and its base state, so overlay memory is about the number of active changesets times the
catalog's size, bounded by evicting overlays unused for `session_idle_timeout` (checked
on every read). There is no cap on the number of cached overlays; one is deferred
until a deployment sets a long `session_idle_timeout` with many writers. An overlay whose
entries no longer apply over the published files (a file and a directory at one path,
or a pending `.md` that is not UTF-8) is never replaced by the published state, which would hide the agent's own pending
edits. Its error names the changeset and how to recover (discard the clashing path or
the changeset):
- a report on that catalog fails with it;
- `search` leaves the catalog out, lists it in `skipped`, and still answers from the
  others;
- `get_concept` and `read_document` go on to the next catalog of the read set, and
  return the error only if none resolves the path.

A database error or `Busy` while looking the changeset up fails the call, so the agent
retries.

The server runs one replica. It notices changes made outside it (a CLI import) through
the catalog's `generation` counter (see "Publish"). A second replica would need the same
check before every read, or Postgres `LISTEN`/`NOTIFY`; that is not planned.

> **Corrected (M16, 2026-11-17).** Several replicas are supported with `[redis]`; see
> `2026-11-17-okf-multi-replica-design.md`. A publish on one replica is seen on another within
> `poll_interval`, as above. Without `[redis]`, one replica is still required.

### Crate layout

A library crate with a thin `main.rs`:

| Module | Responsibility |
|---|---|
| `config` | Load, merge (file, env, flags) and validate configuration |
| `db` | Pool, migrations, and the typed queries for every table |
| `store` | Catalog store over `db`: load a catalog's documents, publish a changeset in one transaction, record revisions, import, export |
| `auth` | Bearer-key middleware; inserts a `Principal { key_id, catalogs, access, default_catalog, actor }` into request extensions |
| `selection` | Resolve the catalog set and write target from tool argument, header/query, key default, server default |
| `catalog` | Per-catalog state: the `RwLock<Arc<Snapshot>>` (with the published workspace and each path's revision), rebuilds, commit times for lint |
| `overlay` | Each open changeset's overlay (the published workspace with its entries applied, and its snapshot), cached per changeset; the `View` a read tool takes |
| `okf::yaml`, `okf::doc`, `okf::markdown`, `okf::paths`, `okf::pystr`, `okf::timestamp` | M1 and M2: the document model, unchanged |
| `okf::ops` | `stamp`, `review`, `question`, `unquestion`, `source`, `log`, `index`, `create`, `edit`, `replace_body`, `set_frontmatter`, `mv`, `split`, `delete`, as pure functions over a `Workspace` |
| `okf::snapshot`, `okf::analysis`, `okf::search` | M2: the snapshot, links report, `oldest`, `sprawl`, `lint`, secret scan, search |
| `okf::workspace` | `Workspace` trait, the disk implementation (import and parity tests) and the in-memory one (snapshots, overlays, tests) |
| `archive` | Tarball reading (import) and writing (export) |
| `mcp` | rmcp `ServerHandler` and `#[tool]` definitions; thin delegation to the modules above |
| `clock` | `Utc::now()` source (injectable for tests) and the NTP offset check |

`okf::*` is pure logic over `Workspace` and a clock, so it needs neither the database
nor disk in tests.

## Tools

The read tools take an optional `catalog` (`search` takes `catalogs`), and an optional
`changeset` to read through that changeset's drafts. The write tools take no `catalog`:
their required `changeset` names it. Results are structured
JSON (rmcp `Json<T>`, `schemars` schemas). Concept paths accept
`/infra/time-server.md`, `infra/time-server` or `/infra/time-server`, as `okf.py` does.

Each result's `structuredContent` is the JSON, and its one text block holds the same JSON
(rmcp's `Json<T>`), rather than a hand-written summary. Errors are results with
`isError: true` and a body `{"error": <variant>, "message": <text>}` plus the `path`,
`catalog` or `problems` they concern; an internal error (database, migration,
filesystem or configuration: the ones the HTTP routes answer with 500) says only that the
log has the details. Without a `catalog` argument, `get_concept`, `read_document` and `history` look
through the selected catalogs in order and answer from the first that has the path, naming
it; the reports (`open_questions`, `oldest`, `sprawl`, `links_report`, `lint`) run on the
changeset's catalog when the call names a changeset (even one the connection does not
select: it stands in for a `catalog` argument), else on the first selected catalog. A
`get_concept`, `read_document` or `search` whose selection leaves out the changeset's
catalog, and a report whose `catalog` argument names another one, is refused (`Refused`,
naming it).

### Read tools (need `read`)

| Tool | Parameters | Result |
|---|---|---|
| `list_catalogs` | none | Catalogs the key can reach (name, description, file count, last change); this connection's selection and default write target, or why there is none |
| `search` | `query`, `catalogs?`, `type?`, `tags?`, `status?`, `limit?` (default 20, at most 200), `changeset?` | Ranked hits across catalogs: catalog, path, title, description, snippet, and the concept's size (`lines` and `chars` of the whole file, frontmatter included, as a read returns it; a changeset read gives the draft's size). A catalog whose overlay cannot be built is listed in `skipped` (catalog and error) and the others still answer. **Corrected (issue #1688):** the query is normalized like the concepts (punctuation split, possessive `'s` dropped, English stemming, stopwords dropped and reported in `ignored_terms`); each content term must occur (substring) in some field, and when no concept matches every term, concepts matching at least half come back with `partial: true`; every hit has a `match` line (`3/3`, `2/3, unmatched: called`), an empty answer a `miss` line, and `total` reports a cut at `limit`. The tier is the best field holding the whole query, else the best holding a term (fields, best first: title/alias, tag, description, body, path words); deprecated concepts last; ties by catalog order, then path. The `tags` filter matches whole tags only, while free text matches tags by substring: the tool description must say so |
| `get_concept` | `path`, `links?`, `raw?`, `section?`, `full?`, `changeset?` | Frontmatter as JSON, the body and its size (`lines`, `chars`); with `links`, resolved outbound links (path, title, description, broken flag) and inbound backlinks; with `raw`, the file verbatim. A body over `concept_outline_chars` (default 20,000) is returned as an `outline` (each heading's text, slug, level, file line, and its section's lines and characters) with `truncated` and a `note`, and `raw` is left out; `full` returns everything anyway. `section` (a heading's anchor slug, which wins, else its text, case-insensitive) returns that section with its subsections at any size; an unknown or ambiguous one is `Refused`, listing the headings or the matching slugs (issue #186) |
| `read_document` | `path?` (default `/index.md`), `changeset?` | Raw text of an `index.md`, `log.md` or `AGENTS.md` |
| `open_questions` | `changeset?` | Every queued `open_questions` entry, grouped by concept, 1-based |
| `oldest` | `n?` (default 5), `open_questions_only?`, `changeset?` | Port of `oldest --json` |
| `sprawl` | `path?`, `n?` (default 5), `changeset?` | Port of `sprawl --json` |
| `links_report` | `mentions?` (default true), `changeset?` | Port of `links --json` |
| `lint` | `changeset?` | Port of `lint --json`, on the published catalog or (with `changeset`) on that changeset's overlay, with a `pending` flag saying which |
| `history` | `path`, `limit?` (default 20, at most 200) | The document's revisions, newest first: revision, op, actor, message, time |
| `pending_changes` | `changeset` | What the changeset holds: each changed path (`create`, `update`, `delete`), its base revision and the revision published now, whether the base is stale, whether it is replayable, and a unified diff against the published text (`/dev/null` for a new or deleted file; non-text files as `Binary files ... differ`; a deletion of a path deleted since, or a file equal to the published one, as a one-line note). Needs only `read`, but only the changeset's key and an `admin` may use a handle, and a `read` key opens none. It reads the entries rather than the overlay, so a changeset whose overlay no longer applies can still be listed and discarded |
| `list_changesets` | `catalog?` | The open changesets the key may use: its own, or for an `admin` key every one in the catalogs it reaches, empty ones included. Each gives its handle, catalog, key, actor, creation and last-change times, `idle` (no change within `session_idle_timeout`) and changed paths. How an agent finds a handle again after a reconnect or a lost context |

Lint's `generated-after-commit` check reads each document's last revision time where
`okf.py` reads its last git commit time; with `changeset`, that changeset's paths count as
uncommitted.

### Write tools (need `write`)

Each takes a required `changeset` (a handle from `open_changeset`; see "Write grouping"
in "Decisions") and acts on that changeset in its catalog. Leaving it out fails the
parameter check before the tool runs. Nothing is visible to anyone else until `publish`,
and a read sees the drafts only when it names the changeset. The parameters below leave
`changeset` out.

| Tool | Parameters | Behavior |
|---|---|---|
| `open_changeset` | `catalog?` (default: the connection's write target) | Opens a new, empty changeset in the catalog and returns its handle. A key may have several open; one that gets no write within 24 hours is discarded (see "Session lifecycle") |
| `create_concept` | `path`, `frontmatter` (object), `body`, `index_summary?`, `index_section?`, `by?` | Validates the path (`new_concept_path` rules: inside the catalog, not reserved, not machinery, must not exist; warns on a non-kebab-case name). Requires `type`. Writes `generated: { by, at: now }` itself and rejects `generated`, `verified`, `reviewed` in `frontmatter`. Renders frontmatter in `KEY_ORDER`. Other keys follow in the caller's order. Strings are quoted only when they must be; mappings and lists of scalars are written in flow style, lists of collections as block lists; JSON numbers and booleans are stored as their text. With `index_summary`, lists it in the folder's `index.md`, creating folder indexes and parent listings as `ensure_index` does, and lists it with its `title`; a summary without a non-blank title, and `index_section` without `index_summary`, are refused. The listing (folder index and `index_section`) is checked before anything is written. Index edits are recorded as replay operations, the concept itself as a free edit |
| `edit_document` | `path`, `old_str`, `new_str`, `replace_all?` | Exact replacement in a concept body or an `index.md`. Without `replace_all`, `old_str` must occur exactly once (`EditMismatch` gives the count); an empty `old_str` is refused. Refuses a match that touches frontmatter, and any result whose frontmatter differs from the original's (none may be added to a document without it, `index.md` included). Refuses `log.md` and machinery |
| `replace_body` | `path`, `body` | Replaces a concept's body; frontmatter unchanged byte for byte; a body that would add frontmatter to a document without it is refused |
| `set_frontmatter` | `path`, `key`, `value` (JSON, or null to delete) | Sets or deletes a descriptive key with a textual edit. Refuses `generated`, `verified`, `reviewed`, `open_questions`, `sources` (dedicated tools) and refuses deleting `type` or setting it to anything but a non-blank string. Values render as in `create_concept`. A document without frontmatter is refused with `okf.py`'s 'has no frontmatter; add it with your editor first' |
| `stamp` | `path`, `field` (`generated` or `verified`), `by?` | Port of `stamp` |
| `review` | `path`, `outcome`, `note`, `questions?`, `by?` | Port of `review` |
| `question` | `path`, `question` | Port of `question` |
| `unquestion` | `path`, `question` (1-based index or exact text) | Port of `unquestion` |
| `add_source` | `path`, `id`, `resource`, `title?`, `author?` | Port of `source` |
| `log` | `text`, `kind?` (`Update`, `Creation`, `Change`, `Import`) | Port of `log`. The only way to write `log.md`. Replayable |
| `index` | `path`, `summary`, `section?`, `title?` | Port of `index`. Replayable |
| `move_concept` | `old`, `new` | Port of `mv`: the concept's listing moves to the new folder (`ensure_index` for a new one) and every link to it is rewritten, keeping its style and anchor. Returns touched files and notes. The old path becomes a deletion entry. Listing and link edits in `index.md` and `log.md` replay at publish (`Unlist`, `ListBullet`, `Relink`); the concept and other linking files are free edits |
| `split_concept` | `path`, `section`, `to`, `type?` (default `Note`; a blank one is refused, as for `create_concept`), `title?`, `description?`, `stub?`, `sources?` (`okf.py`'s `--source` ids), `by?` | Port of `split`; returns touched files and `okf.py`'s notes. The parent and the new concept are free edits; the new listing and link edits in `index.md` and `log.md` replay |
| `delete_concept` | `path` | Removes the concept and its listing in its folder's `index.md` (a replayable `Unlist`); the concept becomes a deletion entry. Its links in `log.md` files become plain text, the link text kept (a replayable `Unlink`, issue #658), since only the `log` tool writes `log.md` and it only appends. Refuses with `StillLinked` while any other document links to it (other `index.md` files included, the folder's own listing bullet not), listing those links. Refuses `index.md`, `log.md`, the root readmes and machinery. An emptied folder keeps its `index.md`, and a note says so |
| `publish` | `message` | See "Publish" below |
| `discard` | `paths?` | Drops the changeset's entries: the named paths, or all of them, which also marks the changeset `discarded`; its handle is refused from then on, so new work needs `open_changeset`. Takes publish's locks in publish's order, so a write queued behind a closing discard is refused and stores nothing |
| `revert` | `path`, `revision` | Adds the document's content at `revision` (or its deletion) to the changeset, for review and publish like any other edit. Subject to every write rule, so machinery cannot be reverted. A revert is a free edit (no replay); a revision whose content is not UTF-8 is refused, and a revived file is not executable (scripts are machinery, which revert refuses anyway). Sending a file the changeset created back to absent leaves no entry for it |

`by` defaults to the key's `actor`. A call may override it (for example `human:pgrace`
when a person really did the verifying); AGENTS.md's honesty rule still applies.

### Rules enforced on every write, before anything is stored

- **Secret scan** (port of `SECRET_RULES`, `ASSIGN_RE`, `_literal_secret`) on the new
  file content; any hit refuses the write and reports the rule and line, with the scan's
  message, which shows the value masked to its first four characters. The scan reads the
  text with universal newlines, as `lint` does, so both report the same line.
- **Frontmatter still parses** after the edit (as `Doc.save` checks).
- **Paths stay inside the catalog**: normalized, no `..`, no absolute paths.
- **Machinery is read-only** through every tool, `revert` included (`okf::rules::is_machinery`):
  `AGENTS.md`, `CLAUDE.md` and `README.md` at the root; the root's `tools/`, `docs/` and
  `tests/` (the template's own development docs and tests); `.claude/`, `install/` (the
  template's setup machinery) and `.git` at any depth, and any other `.git*` component. Only
  import writes them. (`install/`, `docs/` and `tests/`: M5 Decision 4, matching `okf.py`,
  which skips them as non-catalog content since 481357b.) Names match case-sensitively, as
  in `okf.py` and on the case-sensitive store: `agents.md` or `.GIT/` is not machinery. An
  export unpacked onto a case-insensitive filesystem (macOS, Windows) could let such a file
  collide with the real `AGENTS.md`; the server itself never sees that collision.
- **Timestamps come from the server clock** and no tool accepts one.

## Data flow

### Read

1. `auth` hashes the bearer key, looks it up (keys are cached in memory and reloaded
   when `admin_generation` changes; see "Noticing changes made outside the server"),
   and inserts a `Principal`; failures are HTTP 401 (missing or unknown
   key) or 403 (no access to the route).
2. rmcp inserts the HTTP request's `http::request::Parts`, including the extensions the
   auth layer added, into every tool call's request context (verified against rmcp
   3.8.0 while planning M3).
3. `selection` resolves the catalog set.
4. With `changeset`, `ToolContext::pin` resolves the handle (the key's own, or any for an
   `admin` that reaches its catalog). For each catalog, the handler takes an `Arc` of the
   current snapshot, or of the pinned changeset's overlay for that changeset's catalog.
5. The work runs in memory (search uses `rayon` across documents, then merges and ranks
   across catalogs).

### Write

`write::apply` carries every write tool's call into the database:

1. Auth, then `ToolContext::changeset` resolves the `changeset` handle: the row, its
   catalog (the one written), and that the key owns it or is an `admin` reaching that
   catalog; any other key gets `UnknownChangeset`, worded as for a handle that does not
   exist. Then `write` access on that catalog.
2. One transaction takes the catalog row (`FOR KEY SHARE`), then locks the changeset's
   row (`FOR UPDATE`, `store::changesets::lock`) and refuses the write if a publish,
   discard or prune closed it meanwhile, so writes to one changeset, its publish and its
   discard run one at a time. Every changeset transaction takes these locks in that order;
   `catalogs::delete` takes the row `FOR UPDATE` first, so neither side can deadlock the
   other. The overlay is read under that lock, in the same transaction: its cached
   `version` is a cache key, never a concurrency token. Each write holds one pooled
   connection for its whole transaction, so writers queued on one changeset's row lock
   each hold one while they wait; with the pool's 8 connections, enough of them can
   leave reads waiting for a connection. This is accepted for now: one agent's
   writes to one changeset are rarely that concurrent.
3. On a blocking thread, the `okf::ops` function runs on a copy of the connection's
   overlay workspace (the published files plus the changeset's entries). Every path it
   touched then passes the write rules: inside the catalog, not machinery, secret scan,
   frontmatter parses. A touched path the op removed is a deletion if it is published,
   or was at the entry's base revision; otherwise the changeset keeps no entry for it
   (a file it created, then removed), so every deletion entry names something
   published.
4. Each touched path becomes an entry (insert or replace):
   - **base revision:** the existing entry's base (the first edit's), else the live
     revision in the overlay's published snapshot (NULL if there is none);
   - **replay:** edits to `log.md` and `index.md` that come from bookkeeping are also
     recorded as operations: `log` adds a log entry; `index`, `create_concept` (with
     `index_summary`) and the listing changes of `move_concept`, `split_concept` and
     `delete_concept` add, rename or remove an `index.md` bullet. The operations are
     `Log { date, bullet }`, `ListBullet { target, bullet, section, create_section }`,
     `CreateIndex { folder }`, `Unlist { target, bullet }` (remove the bullet listing a
     path; with `bullet`, refuse a listing that changed since), `Relink { redirect }`
     (redirect the links into a moved document or section, in an `index.md` or
     `log.md`) and `Unlink { target }` (turn a deleted concept's links in a `log.md` into
     their link text; issue #658) (`okf::ops::ReplayOp`). A move to another folder is `Unlist` on the old
     index and `ListBullet` on the new one. They are stored as JSON with an `op` tag and
     re-applied by `okf::ops::replay`, which shares its text edits with the ops
     themselves. Text that no operation changes keeps its bytes; text a bookkeeping
     operation changes gets `\n` line endings, as `okf.py` writes, while `Relink` keeps
     the file's own, as `okf.py`'s `rewrite_links` does. The entry keeps the existing replay
     plus the new operations while every edit to it came from one. Any other edit (an
     `edit_document` of an `index.md`, say) clears it for good, so that entry conflicts
     like any other on a stale base.
5. Commit, and drop the changeset's cached overlay; its next read rebuilds it. A
   refused edit stores nothing. So every write after the first rebuilds the overlay
   (a full snapshot, Decision 6 of the M5 plan) while it holds the changeset's row
   lock, and writes queued on one changeset wait for each other's rebuilds. This is
   kept on purpose (M5 Task 13): on the real catalog (193 documents), a debug build
   took about 25 ms per write, and eight writers racing on one changeset all finished
   within about 190 ms. Writes to one changeset are serialized by the row lock in any
   case, so reusing the overlay would only shorten each turn, at the price of keeping
   a cached overlay in step with the entries a write stores.

### Publish

Every write to a catalog's published state (publish, import) runs under that catalog's
**publish lock**: an in-process mutex, plus a Postgres advisory lock
(`pg_advisory_xact_lock` on the catalog id) held by the transaction, so a CLI import
running beside the server is serialized too. Publishes to one catalog therefore run one
at a time, each against the current published state.

1. `ToolContext::changeset` resolves the handle as for a write; a published or discarded
   changeset is refused. Nothing changed (no entries): return `published: false`, and the
   changeset stays open. A blank `message` is refused.
2. Take the in-process mutex, begin the transaction, take the advisory lock, then the
   catalog row (`FOR KEY SHARE`) and the changeset row (`FOR UPDATE`), and check that
   the changeset is still open. If the catalog's `generation` (bumped by every publish
   and import) is newer than the in-memory snapshot's, rebuild the snapshot first, so
   the checks below see the current state.
3. Read the changed paths' rows from `documents` and check each entry's base against
   the current live revision:
   - an entry with a `replay` whose base is stale (the base revision is not the current
     one, or the base is NULL and the path now has a live document, such as a new
     folder's `index.md` that another session created first) has its operations
     re-applied to the current content, as git's `union` merge did for concurrent
     `log.md` lines. The operations are idempotent where that matters (creating a
     folder index that exists, listing a concept already listed);
   - any other entry whose base is stale is a conflict: roll back and return
     `Conflict { files }` with each file's base and current revision. That includes a
     deletion entry with a NULL base, which names a path published after the
     changeset's first edit (a deletion is never replayed), and a replayable entry
     whose path was deleted since its base (replaying would silently re-create a file
     someone else deleted). The changeset stays open;
     the agent re-reads, re-applies and publishes again.
4. Build the overlay (the current snapshot plus the entries, replays applied) and run
   the checks on it:
   - the content rules (secret scan, frontmatter parses) on every changed text file,
     replayed or not (an entry may predate a rule);
   - lint: refuse with `LintFailed` if any **changed** file has errors; errors elsewhere
     and warnings in changed files are returned as warnings (as `okf.py publish` does);
   - links into deleted or moved paths: a document outside the changeset that still
     links to a path this changeset deletes or moves away from is a `link-into-deleted`
     error in `LintFailed`. This catches a link another session published after this
     changeset's `delete_concept` check ran. A move's old path is a deletion entry, so
     the same check covers moves. A split moves no path, and the parent keeps the
     section's heading with a stub linking the new concept (`src/okf/ops/split.rs`), so
     a link to the section's own anchor keeps resolving. A link published meanwhile to
     one of the section's subsection anchors, which moved to the new concept, is a
     `broken-anchor` finding in a file this publish does not change: it is returned as
     a warning and the publish goes through. A move to another folder replays its old
     listing's removal (`Unlist`) only while that bullet still reads as it did; if it
     changed meanwhile, publish is refused (`Refused`), so the change is not dropped.
   A failure rolls back and is returned like any other refusal.
5. Write each changed document (revision + 1, a tombstone's number continued) with its
   derived columns, and a `revisions` row (`create`, `update` or `delete`, the
   publishing key's actor, the changeset id, the message); a file whose result equals the
   published one gets no revision. Bump `generation` if anything was written, mark
   the changeset `published`, and commit.
6. Still holding the in-process mutex (the advisory lock ended with the transaction),
   rebuild and swap the catalog snapshot, and drop the changeset's cached overlay.
   Return the new revisions, the warnings and the replayed paths. A failed rebuild is
   logged; the publish stands and the poll loop rebuilds.

The checks run while the lock is held, so they stay small: one query reads the changed
paths' rows, and the overlay is a full snapshot of the result (about 10 ms for a full
snapshot plus lint of the real catalog in M2's smoke test). Reads never take the lock.
A write that queued on the changeset's row lock behind a publish finds the changeset
closed when the lock is granted and is refused, storing nothing; the agent opens a new
changeset and redoes it.
Like a queued writer (Write, step 2), a publish holds one pooled connection for its
whole transaction, and refreshing a stale snapshot in step 2 needs a second. Publishes
of one catalog are serialized by the mutex, so only many catalogs publishing at once on
a small pool (8 connections) could exhaust it, until the pool's acquire timeout fails
a publish. That is accepted for now, as for queued writers.
The unique constraints are a backstop: a violation still maps to `Conflict`, never to
the opaque `Database` error. After rolling back, publish reads each conflicting path's
live revision again, so `current_revision` reports what is committed.

### Noticing changes made outside the server

The subcommands write to the database directly, beside a running server. Two counters
let the server notice:

- each catalog's `generation`, bumped by every publish and import;
- `admin_generation`, a single-row counter (`server_state`) bumped in the same
  transaction as every `catalog` and `key` subcommand (create, delete, revoke, grant,
  ungrant).

Every `poll_interval` (default 10 s), the server reads both. A changed
`admin_generation` reloads the key cache and the catalog list (loading new catalogs,
dropping deleted ones); a changed `generation` rebuilds that catalog's snapshot. So a
revoked key or ungranted catalog stops working within `poll_interval`, and a CLI import
or new catalog is visible within the same bound, with no restart. Publish also checks
its catalog's `generation` under the lock (step 2), so it never acts on a stale
snapshot.

### Import

`okf-mcp import NAME PATH` or `POST /catalogs/{name}/import`:

1. Read every file of the directory or tarball, with its execute bit. From a
   directory, `.git` (a directory, or the link file a git worktree has), `.worktrees/`
   and `__pycache__/` are skipped, symlinks follow M1's listing contract (inside the
   catalog only), and every other file is kept, dotfiles included (a catalog tracks `.claude/skills/`, `.gitattributes` and
   `.okf-catalog.json`). A tarball's paths are taken as they are, with no prefix
   stripped, so `git archive --format=tar.gz HEAD` on a checkout imports exactly its
   tracked files (the user runs git, the server never does), and so does an export.
   The whole import is refused, listing every offending entry, if the tarball has an
   entry that is a symlink, hardlink, device, FIFO or anything but a regular file or a
   directory; a path with a `..` component, a leading `/`, a non-UTF-8 name or a form
   that `normpath` would change (`./a`, `a//b`); or two entries with the same path. The
   uncompressed total is counted while reading and the import stops once it passes
   `max_import_bytes`, so a small compressed upload cannot expand without bound (the
   HTTP route also caps the request body at the same size).
2. Build a snapshot of it and lint it; report the findings (import does not refuse on
   lint, since it brings in what exists).
3. In one transaction: into an empty catalog, insert every file; with `--replace`,
   write the differences as `import` revisions (unchanged files keep their revision;
   missing ones are deleted, with `delete` revisions whose message is `import`).
   Without `--replace`, importing into a non-empty catalog is refused.
   `--only-machinery` (with `--replace`) limits the comparison and the writes to
   machinery paths: the incoming non-machinery files are ignored and the catalog's are
   kept (step 2 then snapshots the catalog's documents with the incoming machinery,
   under the catalog's lock). `--expect-generation N` refuses the import unless the
   catalog is at generation `N`, which `okf-mcp export` reports on stderr. The report
   lists the added, updated and deleted paths and counts the unchanged ones.
4. Rebuild the snapshot.

### Export

`GET /catalogs/{name}/export` or `okf-mcp export NAME OUT.tar.gz` streams a `.tar.gz`
of the published documents at the archive root (no top-level directory, as `git
archive` writes them), file modes 0755 for executable documents and 0644 otherwise,
mtimes set to each document's `updated_at`. Importing an export into an empty catalog
reproduces every file's content and mode; history and revision numbers are not
exported.

### Session lifecycle

- `open_changeset` creates a changeset (see "Write grouping"), and it stays open until
  `publish` or `discard`, across sessions and restarts: closing an MCP session strands
  nothing, since the handle works on any connection of its key, and a client on MCP
  `2026-07-28` (no sessions) passes the same handle on every request.
- `list_changesets` lists the open changesets the key may use, empty ones included: its
  own, or for an `admin` key every one in the catalogs it reaches, each marked `idle` when
  it has not changed within `session_idle_timeout`. An agent that lost its handle finds it
  there; an admin takes another key's work over by using its handle directly.
- Every poll pass discards empty changesets whose last change is more than 24 hours old
  (a failure is logged and retried at the next pass), so a handle that gets no write
  within 24 hours of `open_changeset` is refused afterwards, with a hint to open a new
  one. Non-empty ones are never pruned: they hold unpublished work, and only `discard`
  (by its key or an admin) or `catalog delete --force` removes them.

## Errors

One `thiserror` enum, `OkfError`:

| Variant | Meaning |
|---|---|
| `NotFound { path }` | No such concept or document |
| `Forbidden { reason }` | Key lacks access to the catalog or operation |
| `CatalogNotSelected { catalog }` | Named catalog does not exist or is not granted |
| `InvalidPath { path, reason }` | Outside the catalog, reserved, machinery (issue #929: a taken path is `AlreadyExists`, not this) |
| `AlreadyExists { path }` | A concept is already at the target of `create_concept`, `move_concept` or `split_concept`; the message names `edit_document` and `replace_body`; HTTP 409 (issue #929) |
| `FrontmatterParse { path, line, message }` | Existing or edited frontmatter does not parse |
| `SecretDetected { path, line, rule, message }` | Write refused by the secret scan; `message` shows the value masked |
| `EditMismatch { path, matches }` | `old_str` found 0 or more than 1 times |
| `LintFailed { errors, warnings }` | Publish refused: lint errors in changed files or links into deleted paths (`errors`), with the rest as `warnings`; HTTP 422 |
| `Conflict { files }` | Publish found documents changed since this changeset read them; `files` lists each path with its base and current revision; HTTP 409 |
| `StillLinked { path, links }` | `delete_concept` refused: other documents link to the concept; `path` and each `links[].source` are catalog-relative with a leading `/` (`/infra/x.md`, `/hub.md`), as tool results (`touched`, `message`) and `Conflict` write them; `links` lists each (source, line). Not counted: its folder's own listing bullet, its links to itself, the root `AGENTS.md`, `CLAUDE.md` and `README.md` (as publish's link check), and links from a `log.md`, which the delete turns into plain text (issue #658); other `index.md` files count; HTTP 409 |
| `Busy` | The database aborted the request to resolve a lock conflict (`40P01`, `40001`); nothing was stored; retry (HTTP 503). The changeset store's entry writes also answer it if their changeset is no longer open, a backstop: `write::apply` locks the changeset first and refuses a closed one with `Refused` (see "Publish") |
| `UnknownChangeset { changeset }` | No changeset with this handle that the key may use: none exists, it belongs to another key, or its catalog is out of the key's reach, all worded alike so a key cannot probe for other keys' handles; HTTP 404 |
| `Database` | Any database failure (details logged, not returned) |
| `Io` | Filesystem errors (import, export) |

Every catalog path in an error body is catalog-relative with a leading `/` (M8 Decision 9):
`path`, `files[].path`, `links[].source`, `errors[].file` and `warnings[].file`.
`OkfError::to_json` adds the `/`, so the variants' fields and messages keep their
internal forms. Two exceptions: an `InvalidPath` whose path is empty or climbs out of the
catalog once normalized (`../x`, `infra/../../x.md`) echoes it as given, and `Io`'s
`path` (sometimes a filesystem path or an archive entry's name) is written unchanged.
Report results (`lint`, `oldest`, `sprawl`, `links_report`) keep `okf.py`'s unprefixed
paths for parity, so the same lint finding is `/a.md` in a `LintFailed` error and `a.md`
in `lint`'s result, on purpose.

The ported `okf.py` commands (`stamp`, `review`, `question`, `unquestion`, `add_source`,
`log`, `index`) refuse with `okf.py`'s own words: its `die(msg)` is `Refused { reason: msg }`,
except where a variant above already names the problem (`NotFound`, `InvalidPath`,
`FrontmatterParse`, and `Shape` for an `open_questions` or `sources` that is not a list).

Mapping:

- Auth failures are HTTP 401 or 403 before MCP is involved.
- Domain errors are MCP tool results with `is_error: true` and a structured body, so the
  agent can correct itself.
- Protocol-level JSON-RPC errors are only for malformed calls.

Logging uses `tracing`. Never logged: API keys, `DATABASE_URL`, or matched secret text.

## Time

All timestamps come from `chrono::Utc::now()` through the `clock` module (formatted
`%Y-%m-%dT%H:%M:%SZ`). At startup and every 15 minutes, the server queries the GPS
stratum 1 time server (`time_server` in config) over NTP and logs at `error` if the
offset exceeds 2 seconds (and at `warn` when the query fails; the query times out after
5 seconds, DNS included). `/healthz` reports the last check (`clock`: `ok`, `checked_at`,
and `offset_ms` and `stratum` when it succeeded; `null` without a `time_server`). The
server's name and any error go only to the logs, since `/healthz` is public. It never
changes `/healthz`'s status: a time-server outage must not take the server out of
service. Lint's future-timestamp check keeps `okf.py`'s 2-minute slack. Revision times are written by the server
(`Utc::now()`), not by Postgres's `now()`, so they follow the same clock.

## Testing

- **Unit tests** in `#[cfg(test)]` modules for every function, against the in-memory
  `Workspace` and an injected clock: YAML parsing and rendering edge cases, byte
  preservation, slugs and repeat numbering, footnote handling, `insert_index_bullet`
  placement, `log` heading insertion, secret rules, sprawl scoring, path validation,
  replay of `log` and `index` operations onto changed text.
- **Property tests** (Hegel): render then parse returns the same values; textual edits
  change only the target key's lines; any frontmatter the server writes parses;
  replaying `log` operations onto any interleaving keeps every entry.
- **Differential parity tests against `okf.py`** (M1 and M2): a committed synthetic
  corpus with golden outputs, and the real catalog from the local checkout named by
  `OKF_PARITY_CATALOG`, never copied into this repository.
- **Database tests** against a throwaway Postgres started by `testcontainers` (the
  machine has Docker): migrations, publish with and without conflicts, concurrent
  publishes of `log.md`, import then export round trip byte for byte (including the
  real catalog when `OKF_PARITY_CATALOG` is set), key grants, changeset survival across
  a restart.
- **End-to-end tests** of the HTTP server with rmcp's client: missing, wrong and
  read-only keys; catalog precedence (argument over header over key over server
  default); a full create, link, index, log, publish cycle; export of the result.

## Deployment

The server runs at `https://okf-mcp.example.com`, behind bearer keys (every route but
`/healthz`). `docs/operations.md` is the generic operator guide; this section says what
the deployment is.

- **Image:** a multi-stage `Dockerfile`: a Rust build stage, then `debian:bookworm-slim`
  with CA certificates only (no git; the binary links no OpenSSL), running as a non-root
  user. `.github/workflows/image.yml` builds it on a `v*` tag and pushes
  `ghcr.io/petergrace/okf-mcp:<version>` and `:sha-<short>` with the workflow's own
  token (a manual dispatch pushes only `:sha-<short>`); there is no `latest`, so a deployment pins a version. The workflow runs no
  gates. The cluster pulls the image through the site's registry mirror, and the
  Deployment names the mirror's path for it.
- **Manifests:** only in the site's private Argo CD source repository, because this
  repository is public and the manifests name internal addresses and secret paths. They
  hold a one-replica Deployment (strategy `Recreate`; a startup probe, readiness on
  `/healthz`, liveness on TCP only, listening on `[::]:8080`), a ConfigMap, a Service
  and an ingress-nginx Ingress with a cert-manager certificate (buffering off and long
  timeouts for `/mcp` streams, a body limit above `max_import_bytes`). No PVC. A tag
  bump in that repository is the deploy step.
- **Database:** a 3-instance CloudNativePG cluster of its own. `DATABASE_URL` is its
  generated app secret's `uri`.
- **TLS to Postgres:** `verify-full`, set by `PGSSLMODE` and `PGSSLROOTCERT` (the
  cluster's CA certificate, mounted as a file), never by the URL (see "Configuration").
- **Backups:** plugin-barman-cloud archives the WAL continuously and a daily
  `ScheduledBackup` takes a base backup, both to an S3-compatible object store, with a
  key allowed only on its own bucket, from the site's secret store through an
  `ExternalSecret`. The `ObjectStore` must name the store's region, or barman-cloud
  signs for the AWS default and the store refuses it. A restore drill was done: a
  backup restored into a scratch cluster matched the live database document for
  document (`docs/operations.md`, "Restore", is the tested procedure).
- **Clock check:** `time_server` names the site's NTP server; `/healthz` reports the last
  check (see "Time").

## Milestones

| Milestone | Delivers |
|---|---|
| M1. Core library (delivered) | `okf::yaml`, `okf::doc`, `okf::markdown`, `okf::workspace`, `clock`; the parity test harness ([plan](../plans/2026-10-26-okf-mcp-m1-core-library.md)) |
| M2. Analysis (delivered) | `lint`, links report, `oldest`, `sprawl`, secret scan; snapshot and search; `okf::timestamp` ([plan](../plans/2026-10-27-okf-mcp-m2-analysis.md); PRs #17-#30) |
| M3. Storage (delivered) | `config`, `db` and migrations, `store`, `archive`; `catalog` with snapshot swap and the cached mention matcher; import and export subcommands; `catalog` and `key` subcommands; revision-based commit times for lint. Export then import reproduces the real catalog's file contents and modes byte for byte ([plan](../plans/2026-11-02-okf-mcp-m3-storage.md); PRs #48, #49 and #51-#61) |
| M4. Read-only server (delivered) | axum, rmcp, auth, `selection`, the read tools that need no changeset (including `history`), the import and export routes, `/healthz`, the poll loop, `okf-mcp serve`. Deployable and useful on its own ([plan](../plans/2026-11-02-okf-mcp-m4-read-only-server.md); PRs #76-#86) |
| M5. Writes (delivered) | Changesets, overlays, `okf::ops`, the content and bookkeeping write tools, `publish` with conflicts and replay, `discard`, `revert`, `pending_changes`, `stranded_sessions`, `adopt_changeset`, `lint pending` ([plan](../plans/2026-11-03-okf-mcp-m5-writes.md); PRs #104-#117) |
| M6. Restructuring (delivered) | `move_concept`, `split_concept`, `delete_concept`; `ReplayOp::Unlist` and `ReplayOp::Relink`; byte parity with `okf.py`'s `mv` and `split` ([plan](../plans/2026-11-03-okf-mcp-m6-restructuring.md); PRs #129-#137) |
| M7. Deployment (delivered) | Dockerfile and the GHCR image workflow, k8s manifests (in the site's Argo CD repository), CNPG database with backups and a restore drill, NTP check, TLS to Postgres, operator docs ([plan](../plans/2026-11-03-okf-mcp-m7-deployment.md); PRs #149-#157) |
| M8. Changeset handles (delivered) | Server-issued changeset handles instead of connection labels: `open_changeset`, a required `changeset` on writes and the changeset tools, an optional one on reads, `list_changesets`; `/`-prefixed paths in every error payload; release and rollout of 0.8.0 ([plan](../plans/2026-11-03-okf-mcp-m8-changeset-handles.md); PRs #167-#172) |

Per the project's `CLAUDE.md`, each iteration adds a dated note under `changelog/`.

CI is deferred (pgrace, 2026-11-03): the gates (`cargo fmt --check`, `cargo clippy
--all-targets -- -D warnings`, `cargo test`, `cargo doc` with `-D warnings`, live parity,
the real-catalog round trip and, at a milestone's end, the release smoke test) run
locally before each merge.

### What M2 shipped differently

The M2 plan's "Simplifications and deviations relative to the design" has the full list;
the ones that change this design:

- The snapshot is `okf::snapshot`, not part of `catalog` (see "In-memory snapshot"), and
  search is its own module, `okf::search`.
- The secret scan runs on every file once, inside `Snapshot::build`, so `lint` reads the
  findings rather than walking the catalog again. `tools/okf.py` is skipped, as `okf.py`
  skips itself.
- `lint` takes commit times as an input (`Option<&CommitTimes>`); M3 fills it from
  revisions.
- Parity compares parsed JSON values, not bytes: `json.dumps` escapes non-ASCII and
  serde_json writes it raw. Key order is checked separately.
- Known divergences from `okf.py`, kept on purpose and documented in the module that has
  each: a list or mapping `status` is reported with its `repr` (`okf.py`'s lint crashes);
  a naive timestamp in `oldest` is ignored, as is a fallback `at:` value that is not a
  date (`okf.py` crashes on both); ISO week dates and fractional-second offsets are
  rejected; a link escaping the catalog root is always broken; symlinks follow M1's
  listing contract, and non-UTF-8 file names are skipped; `resolve_concept` only finds
  snapshot documents (not a file in a dot-directory); the root `AGENTS.md`, `CLAUDE.md`
  and `README.md` are in the snapshot but outside the link graph. Sprawl scores match
  `okf.py` on Python 3.12 or later, whose float `sum()` is compensated.

### What M3 shipped differently

The M3 plan's "Simplifications and deviations relative to the design" and its dated
`Corrected` notes have the full list; the ones that change this design (most are
already written into the sections above):

- The in-memory workspace holds every file's bytes and execute bit itself, rather than
  the store keeping them beside a text-only workspace, so a link to an image resolves
  (see "In-memory snapshot"). `MemWorkspace::from_stored` refuses the trees a disk
  write can never produce: two paths that normalize to the same one, and a file that
  is also another file's directory (`a` beside `a/b.md`).
- Text means valid UTF-8; NUL no longer matters, since content is `bytea` (see
  "Storage").
- The configuration file holds only `max_import_bytes` until later milestones add
  their fields; unknown keys are ignored (see "Configuration").
- Every subcommand that touches the database runs the embedded migrations on connect;
  `migrate` stays for deploy hooks (see "Process and routes").
- `api_keys.default_catalog_id` references `catalogs` (`ON DELETE SET NULL`) instead of
  naming the catalog (see "Storage"). `key grant` and `key ungrant` refuse a key
  created with `--all`, whose grants are not per catalog.
- The schema indexes the foreign keys a catalog or key delete looks up, and
  `revisions`' key is its primary key (named `revisions_catalog_id_path_revision_key`)
  rather than a separate unique constraint.
- Import writes rows one at a time inside one transaction. On the real catalog (225
  files) the whole import, lint included, took 79 ms in release mode. It skips a file
  whose bytes and execute bit are unchanged, so with `--replace` an unchanged file keeps
  its revision and its derived columns; a later change to how the derived columns are
  computed must therefore ship a backfill, since re-importing identical bytes cannot
  repair them. After taking the catalog lock, import (like `catalog delete`) looks the
  catalog up again, so a concurrent delete is reported as an unknown catalog.
- A tarball import also refuses a file that is also another file's directory and a
  path holding a control character (a pax `path` record can carry a NUL, which
  Postgres `text` cannot store); names are shown escaped in the problem list. A
  directory import stays lenient on purpose (M1's listing contract, documented in
  `src/archive.rs`): a symlink inside the catalog is flattened to its target's bytes,
  and a dangling or outside symlink, a special file and a non-UTF-8 name are skipped
  with a warning, so `git archive --format=tar.gz HEAD | okf-mcp import NAME -` is the
  exact path.
- A file dropped by `import --replace` gets a `delete` revision with `message =
  'import'`, as step 3 of "Import" says; a tombstone row keeps an empty `content`.
- Export reads the catalog and its documents in one `REPEATABLE READ, READ ONLY`
  transaction, so a catalog deleted concurrently is either unknown to the export or
  exported whole as it was, never half-deleted.
  The CLI builds the archive in memory and writes a file through a temp file renamed
  into place, so an unknown catalog or a failed write leaves no truncated file.
- `CatalogState` builds its snapshot in a `REPEATABLE READ, READ ONLY` transaction and
  serializes rebuilds of one catalog with an async mutex: concurrent `refresh` calls
  build and swap once, so M4's poll loop and M5's publish need no lock of their own
  for it.
- `catalog delete` locks the catalog row and its open changesets `FOR UPDATE` after the
  advisory lock, so a concurrent changeset write cannot slip past the unpublished-work
  check. M5's write path must take `catalogs::lock` before touching changesets, or touch
  the catalog row (or create the changeset) before writing entries, or retry on
  SQLSTATE `40P01`, or it can deadlock with a delete (the M3 plan's note for M5).
- Lint's commit time is the document's last revision time, so after a first import
  every document's "commit" is the import time, and `generated-after-commit` cannot
  flag a stamp that falls between the real git commit and the import. The server has
  no git; this is the closest equivalent.
- The markdown walk and `new_concept_path` follow `okf.py` 481357b (the catalog
  template's adoption): `install/` is skipped at any depth and `docs/` and `tests/` at
  the catalog root, and `new_concept_path` refuses those first components as it does
  `tools/`. So `Snapshot::resolve_concept`, which sees only walked documents, does not
  find a file there; `paths::resolve_concept` checks the workspace and still does, as
  `okf.py`'s does. Import, export and the secret scan still see every file.
- Open question for M5: the read-only machinery list in "Rules enforced on every
  write" (`AGENTS.md`, `CLAUDE.md`, `README.md`, `tools/`, `.claude/`, `.git*`) does not
  include `install/` or the root `docs/` and `tests/`, which `okf.py` now skips (#50).
  `new_concept_path` already refuses a concept there; whether every write tool treats
  them as read-only machinery is decided with the write path. Decided in M5 (Decision 4):
  they are machinery, at the depths given in "Rules enforced on every write".

### What M4 shipped differently

The M4 plan's "Simplifications and deviations relative to the design" and its dated
`Corrected` notes have the full list; most are already written into the sections above.

Deviations planned:

- Keys are looked up by their SHA-256 in a `HashMap`, not compared in constant time
  (see "Configuration"); `keys::matches` stays for callers comparing one stored hash.
- A tool result's text block is the JSON itself (rmcp's `Json<T>`), not a hand-written
  summary (see "Tools").
- Report tools wrap `okf.py`'s JSON lists in an object (`oldest` gives `{"rows": [...]}`,
  `sprawl` `{"reports": [...]}`), so every output schema has an object root; the rows are
  unchanged.
- `open_questions` reuses `oldest` with `open_questions_only`, numbering each concept's
  questions; concepts come stalest first.
- The export is built in memory and returned with a `Content-Length`, not streamed (the
  real catalog's is about 450 KB, 39 ms through the route).
- The import route's body cap is `max_import_bytes` plus 0.1% and 64 KiB of gzip slack;
  the exact limit is enforced on the decompressed stream.
- The poll loop reads `admin_generation` and the catalog list (`id`, `name`,
  `generation`) every tick, so a new, deleted or re-created catalog shows up whether or
  not `admin_generation` moved; a moved `generation` triggers `CatalogState::refresh`.
  Passes are serialized: each `poll` (the loop's or a test's) holds one async mutex.
- A catalog that does not exist or that the key does not reach is 404 on the routes and
  `CatalogNotSelected` in tools, never 403, so a key cannot probe which catalogs exist;
  403 is only for a reachable catalog the key's level does not allow.
- No timeout on `/mcp` (see "Process and routes").

Plan corrections (each a dated `Corrected` note in the plan):

- **#65 (config):** `max_import_bytes`' doc names the route's cap with slack;
  `allowed_hosts` defaults through `Vec::from`; a blank `allowed_hosts` entry is refused
  at load (review of PR #76).
- **#66 (auth):** the code shipped as planned; its tests also cover a stored hash that is
  not 32 bytes, a revoked key, a `Basic` header, `WWW-Authenticate: Bearer` on every
  401, and a failed `reload` keeping the old cache.
- **#67 (selection):** an empty connection list counts as unset, so no `Selection` is
  empty; a header naming nothing falls back to `?catalogs=`; repeated headers and
  parameters are one list; a non-ASCII header is decoded as UTF-8 so a garbled name
  fails by name instead of silently falling back; the `Refused` message names
  `?catalogs=`.
- **#68 (app and poll loop):** a failed key reload or `admin_generation` read is logged
  and the catalog half of the pass goes on, so `poll` fails only on reading the catalog
  list; a generation whose stored data fails to build is remembered as broken and not
  rebuilt every tick (the old snapshot stays, or a never-loaded catalog stays out) until
  the generation moves, while database errors are retried; five more tests.
- **#69 (mcp core):** a `#[tool]` method must write `Result<Json<T>, CallToolResult>`,
  since rmcp's macro finds the output schema in the written return type and a type alias
  hides it; `ToolResult`, `tool_error` and `reply` are `pub`; `read_set` and `one` take
  the `catalog` argument as a one-element slice; `clippy::result_large_err` is allowed
  where a function returns `CallToolResult` as its error.
- **#70 (http and serve):** `AppError::status()` is public; a timed-out request gets 503,
  not 408, through `http::timeout_layer()`; every 500 (`is_internal` now covers `Io` and
  `Config`) is logged with its details and redacted in the body; Ctrl-C that cannot be
  registered no longer shuts the server down at once; requests are logged at INFO by
  default (`DEFAULT_LOG_FILTER`); `serve` cancels the shutdown token and awaits the poll
  loop on every return; `/healthz` has its own 2-second deadline around `SELECT 1` (pool
  acquire included). The crate is Unix-only (`tokio::signal::unix`).
- **#34 (search):** doc-comment line breaks stay in schemars descriptions, so
  `tags`' comment keeps "whole tags only" on one line; the merge sorts unstably on a total
  order; `limit` is capped at 200 (the `search` row above says so).
- **#71 (get_concept, read_document):** shipped as planned, with `Doc::body`'s doc test
  and more assertions (first catalog wins, refusals do not stop the search, a
  duplicate-key frontmatter gives null `frontmatter` with `frontmatter_error`), and a test
  that both tools list object output schemas.
- **#72 (history):** `limit` is capped at 200 and 0 counts as 1; the shared test helper
  `files` lives in `archive` (test-only); the tool description says `log.md`, indexes
  and other files have a history too.
- **#73 (reports):** shipped as planned; doc comments gained Arguments and Returns, and a
  test calls the `#[tool]` methods with request `Parts` to cover selection and path
  errors.
- **#74 (archive routes):** the routes shipped as planned, then review of PR #86 changed
  the import: the key is checked before the body is read (a key that may not import
  cannot make the server buffer an upload), the import is not behind `timeout_layer()`,
  only its upload is bounded (503 with the `Timeout` error JSON, nothing imported), and
  the import and refresh have no deadline. The export answers with
  `Content-Disposition: attachment; filename="<name>.tar.gz"`. A refresh that fails
  after a committed import is logged and the report still returned.

### What M5 shipped differently

The M5 plan's "Decisions taken while planning", its "Simplifications and deviations
relative to the design" and its dated `Corrected` notes have the full list; most are
already written into the sections above.

Deviations planned:

- Changesets are per (catalog, key, label), not per (MCP session, catalog). The label
  is the connection's `X-OKF-Changeset` header, else `?changeset=` on the MCP URL, else
  `default`; never the MCP session id, which changes on every reconnect and would strand
  an unlabelled client's edits (see "Write grouping" and "Session lifecycle").
- An MCP session is bound to the key that opened it; any other key naming it gets 404,
  as for an unknown session (see "Process and routes").
- Lock order: every changeset transaction takes the catalog row `FOR KEY SHARE`, then
  the changeset row; `catalogs::delete` takes the row `FOR UPDATE` first. A deadlock or
  serialization failure (`40P01`, `40001`) is `Busy`, which says to retry (see
  "Storage").
- `install/`, the root `docs/` and the root `tests/` are read-only machinery for every
  write tool, `revert` included (see "Rules enforced on every write").
- No derived-column backfill: M5 does not change `Derived::of`, and publish computes the
  derived columns of every document it writes.
- Overlays are rebuilt whole (a full `Snapshot::build`) and cached per changeset while
  its `version` and the base snapshot's `generation` are unchanged; no incremental
  snapshot (see "Write", step 5).
- The bookkeeping ops are checked byte for byte against `okf.py` (an `ops` command in
  the parity shim, a golden and a live test).
- No discard when an MCP session closes (rmcp 3.8 has no per-session close hook, and
  changesets outlive sessions on purpose); the 24-hour prune of empty changesets stays.
- `stranded_sessions` lists open, non-empty changesets idle past
  `session_idle_timeout`, since a closed session is no longer observable.
- `publish` with nothing to publish returns `published: false` rather than an error.
- `LintFailed` is HTTP 422.
- Publish records the publishing key's actor on its revisions.
- A file whose publish result equals the published one gets no revision.
- Links into deleted paths are `link-into-deleted` errors in `LintFailed`.

Found while building it:

- **A write queued behind a publish or discard opens a new changeset, not `Busy`**
  (Tasks 10 and 11). The write waits in `get_or_create`'s `SELECT ... FOR UPDATE`, and
  when the closing transaction commits, Postgres re-checks `state = 'open'` against the
  updated row, finds none and the write opens a new changeset. No edit is lost.
  In M5, `write::apply` kept a `Busy` branch as a defensive check that no test reached.
  (Replaced in M8: a write names its changeset by handle, so one queued behind a closing
  publish or discard is refused with `Refused` and stores nothing; that refusal is
  tested, and `write::apply` has no `Busy` branch for it.)
- **Pooled connections are a known limit, accepted for now** (Tasks 8 and 10). Each
  write holds one pooled connection for its whole transaction, so writers queued on one
  changeset's row lock each hold one while they wait; a publish holds one and needs a
  second to refresh a stale snapshot. On the 8-connection pool, many queued writers can
  leave reads waiting, and many catalogs publishing at once could exhaust it until the
  acquire timeout fails a publish (see "Write", step 2, and "Publish").
- **A broken overlay does not hide other catalogs** (Task 7). When a later publish
  makes a pending entry clash with a published file, `search` lists that catalog under
  `skipped`, `get_concept` and `read_document` try the next catalog and return the
  overlay's error only if none has the path, and the reports return the error. The
  error names the changeset and says to `discard` the clashing path.
  `pending_changes` reads the entries, not the overlay, so such a changeset can still be
  listed and discarded.
- **The overlay is rebuilt under the row lock on every write** (Task 13): about 25 ms
  per write in a debug build on the real catalog, and eight racing writers on one
  changeset done within about 190 ms, so the rebuild was kept (see "Write", step 5).

Plan corrections (each a dated `Corrected` note in the plan):

- **#90 (changesets):** `migrate_applies_the_schema` counts `MIGRATOR`'s migrations
  rather than asserting one; `From<sqlx::Error>` logs a retryable driver error at `warn`
  before answering `Busy`; a 12th test pins the conflict path's `FOR UPDATE` against
  the prune's `SKIP LOCKED`; "Lock order" covers key deletes (review of PR #106).
- **#91 (frontmatter ops):** `OpOutcome::record` moved to Task 3, its first caller;
  `Doc::remove_lines` is `pub(crate)`; a 14th test pins `unquestion`'s two removal
  paths against `okf.py` (review of PR #105). A public doc comment may not link the
  crate-private `load_concept`, `save` or `refused`.
- **#93 (log, index, replay):** the Hegel properties are derandomized; rustdoc link and
  HTML fixes; `index` refuses a list or mapping `title` (where `okf.py` crashes), with an
  8th test, and `ensure_index`'s doc gives its real order (review of PR #107).
- **#94 (content ops):** `editable_path` starts from `rules::check_path`; after review
  of PR #109 (three rounds), `EditMismatch`'s wording, a blank `title` or `type`
  refused, `index_section` needs `index_summary`, `edit_document` and `replace_body`
  refuse any change to frontmatter (closing a hole that could forge `generated`,
  `verified` or `reviewed` in a document without frontmatter), and `create_concept`
  checks its listing before writing anything.
- **#92 (write rules):** `is_machinery` takes the first component with one
  `split_once`; the machinery question was marked decided.
- **#95 (identity):** shipped as planned; the File map credits `app_at` to Task 7.
- **#96 (overlays):** `Overlays::lookup` also drops idle and outdated entries;
  `build_overlay` names the changeset in an `InvalidPath`; after review of PR #111 (four
  rounds), the broken-overlay rules above (`SearchResult::skipped`,
  `is_broken_overlay` matching only `InvalidPath`).
- **#98 (write path):** `Overlays::get` takes an executor, and `apply` passes its own
  transaction, so a cache miss needs no second pooled connection while the row lock is
  held (with the pool, eight queued writers could each wait for the acquire timeout); a
  gone path that was never published leaves no entry, so every deletion entry names
  something published; `WriteReport.touched` lists only paths with an entry;
  `set_frontmatter`'s `value` is required, and only an explicit null deletes (review of
  PR #112, two rounds).
- **#99 (bookkeeping tools):** no mirror enums: `StampField` and `LogKind` derive
  `JsonSchema` themselves (and `LogKind` a `Default`); `review`'s test uses
  `verified`; a sixth test checks that a refused op stores nothing (review of PR #113).
- **#100 (publish):** the queued-write finding above; a deletion entry is never
  replayed; a replayable entry whose path was deleted since its base is a `Conflict`;
  the unique-violation backstop re-reads current revisions after rolling back; a no-op
  publish closes the changeset with no revisions; the pool note above (review of PR
  #114, two rounds).
- **#101 (discard, revert, pending):** `discard` takes publish's locks in publish's
  order, and an empty `paths` list returns at once; `pending_changes` reads entries,
  not the overlay, and gains `current_revision` and `stale`; reverting a created file
  to absent leaves no entry; one-line diff notes for a deletion of a path deleted since
  and for bytes equal to the published ones (review of PR #115, two rounds).
- **#97 (stranded, adopt, prune):** after review of PR #110, `adopt_changeset`
  re-reads the changeset under `changesets::lock` and checks it on the locked row (the
  first draft's version check is gone); `stranded` filters by key and catalog in SQL;
  the prune runs right after the key reload in `poll`.
- **#102 (end-to-end):** six tests, not five (two unlabelled connections of one key
  share `default`); the overlay rebuild was measured and kept; the restart test uses no
  label; after review of PR #116, `restart` awaits the old server's serve task before
  starting the new one.
- **#103 (wrap-up):** the smoke test shipped as planned; `write::apply`'s doc says its
  `Busy` branch for a closed changeset is defensive.

### What M6 shipped differently

The M6 plan's "Decisions taken while planning", its "Simplifications and deviations
relative to the design" and its dated `Corrected` notes have the full list; most are
already written into the sections above.

Deviations planned:

- The listing changes are two new replay operations: `Unlist { target, bullet }`
  removes the bullet listing a path, refusing (with `bullet`) a listing changed since,
  and `Relink { redirect }` redirects the links into a moved document or section. A
  move across folders is `Unlist` plus `ListBullet`.
- Link rewrites in `log.md` replay like those in `index.md` (plan Decision 7); in
  every other document they are free edits.
- `delete_concept` refuses with a new error, `StillLinked { path, links }` (HTTP 409);
  links from `log.md` and other `index.md` files count, the folder's own listing does
  not; an emptied folder keeps its `index.md`. (Issue #658 later stopped `log.md` links from refusing:
  the delete turns them into plain text with a replayable `Unlink`.)
- `split_concept`'s `type` defaults to `Note`, and its `sources` is `okf.py`'s
  `--source`.
- `history` stays per path: a move ends the old path's history with `delete` and
  starts the new one's with `create`.
- No derived-column backfill: M6 does not change `Derived::of`.

Found while building it:

- **A split's folder listing must replay ahead of its link rewrite** (#123, review of
  PR #133). `okf.py split` rewrites links before it lists the new concept, and the op
  first recorded its `ListBullet` and `Relink` in that order. Replayed so, the
  `Relink` made the index link the new concept first, `ListBullet`'s replay then
  skipped an index that already linked it, and the listing was lost. The op now
  records `ListBullet` ahead of `Relink` on the same index; the two edits commute on
  the op's own text, so the result is unchanged there.
- **A link to a split-out section keeps resolving** (#126, Brooke's review of PR #135).
  The parent keeps the section's heading over the stub, so only links to the section's
  subsection anchors break, and those are `broken-anchor` warnings at publish (plan
  Decision 18, corrected; see "Publish", step 4).
- **A bad stored `Relink` is an error, not a panic** (#121, review of PR #130). The
  replay's empty workspace resolves links into `from` correctly only while `from` is a
  concept; a stored op is read from the database, so a non-concept `from` returns
  `Refused` in every build profile rather than a `debug_assert!`.
- **Two more divergences from `okf.py`, where it crashes or writes a bad file:** an
  `mv` target below an existing file is `InvalidPath` "a parent component is a file",
  refused before anything is written (#122, review of PR #131; `okf.py`'s
  `os.makedirs` raises); a blank `split_concept` `type` is refused, as
  `create_concept` and `set_frontmatter` refuse one (#125, review of PR #134;
  `okf.py split --type ""` writes `type: ""`); the planned ones (a frontmatter parse
  error in `mv`, a list `status` in `split`, a missing root `index.md`) stand.
- **A delete's emptied index keeps its blank line** (#124). `Unlist` removes only the
  bullet's line, so `"# X\n\n* [A](a.md)\n"` becomes `"# X\n\n"`; trimming it in the
  op alone would make the op and its replay disagree.
- **Publish needed no change** (#126). Every publish test of moves, splits and deletes
  passed against M5's publish, so there is no T7 -> T8 edge.

Plan corrections (each a dated `Corrected` note in the plan):

- **#120 (relink):** the module docs name only code that exists, each later task adding
  its op; the `Relink` arm's concept check (review of PR #129).
- **#121 (Unlist, Relink):** the `Relink` arm returns `Refused` on a non-concept `from`
  instead of a `debug_assert!`; an `Unlist` with no file stays `NotFound`, as `Log` and
  `ListBullet` do; three more tests (review of PR #130). `py_truthy_str` carried a
  temporary `#[cfg_attr(not(test), expect(dead_code))]` until Tasks 3 and 4 gave it
  callers and deleted it.
- **#122 (move_concept):** `MemWorkspace::check_placement` (shared with `write_atomic`)
  refuses an `mv` target below a file before anything is written, the third
  documented divergence, with three more unit tests (review of PR #131); the shim's
  git stub is a named, annotated function.
- **#123 (split_concept):** `# Errors` names `load_concept`'s errors instead of linking
  the crate-private function; the `ListBullet`-before-`Relink` order above, with a
  seventh test; the parity fixture's `splits/index.md` links `parent.md#detail`, so
  the golden checks a split's anchor rewrite in an `index.md` against `okf.py`
  (review of PR #133).
- **#124 (delete_concept):** the emptied index keeps `"# X\n\n"`; `links_into` drops
  a redundant `#fragment` filter; nine tests (one more from the claims audit, two from
  review of PR #132), and `# Errors` names `Io` for a non-UTF-8 markdown file.
- **#125 (tools):** `split_concept` refuses a blank `type` in the op, through a shared
  `okf::ops::blank_type()`, a deliberate divergence from `okf.py`; six tool tests
  (review of PR #134).
- **#126 (publish tests):** twelve tests, not eight; Decision 18 corrected as above;
  a `tombstoned` helper (Brooke's reviews of PR #135).
- **#127 (end-to-end):** shipped as planned.
- **#128 (wrap-up):** shipped as planned.

### What M7 shipped differently

The M7 plan's "Decisions taken while planning", its "Simplifications and deviations
relative to the design" and its dated `Corrected` notes have the full list; most are
already written into the sections above.

Deviations planned:

- **The manifests live only in the private Argo CD source repository** (plan Decision
  5). This repository is public and the manifests name internal addresses, secret paths
  and bucket names, so it carries generic operator docs (`docs/operations.md`, with
  `example.com` names) instead.
- **The image is on GHCR, built by GitHub Actions on tags** (Decision 6), not pushed to
  a site registry: `ghcr.io/petergrace/okf-mcp`, `<version>` and `sha-<short>`, no
  `latest`, actions pinned to commit SHAs, and the built-in token, so no credential
  lives on a workstation. The workflow is not CI: it runs no gates. The cluster pulls
  through the site's registry mirror, and the Deployment requests the mirror's path
  itself.
- **The NTP check is a hand-written SNTPv4 client** (`src/ntp.rs`, Decision 7), with no
  new dependency, and **`/healthz` reports it without depending on it**: the status
  never changes with the clock, and `clock` carries only `ok`, `checked_at`,
  `offset_ms` and `stratum`, since the route is public (see "Time").
- **TLS to Postgres is configured by the environment** (Decision 8): sqlx's
  `tls-rustls-ring-webpki` feature and libpq's `PGSSLMODE`/`PGSSLROOTCERT`, so
  `db::connect` did not change (see "Configuration").
- **The pod listens on `[::]:8080`** (Decision 9): the cluster is IPv6-primary and the
  kubelet's probes reach the pod's IPv6 address. `DEFAULT_LISTEN` stays `0.0.0.0:8080`
  for local runs.
- **`StillLinked`'s paths gained their leading `/`** (Decision 12, the M6 follow-up),
  matching tool results and `Conflict` (see "Errors"). Other `OkfError` variants'
  paths kept no leading `/` until M8 Task 1 prefixed them in every error payload.

Found while building it:

- **sqlx reports a rustls certificate refusal as `Io`, not `Tls`** (#143). The TLS
  test's refusal case must therefore read the error's message for `UnknownIssuer`; a
  bare `is_err()` would pass for a connection refused for any reason.
- **A TLS backend changes connections that set no mode** (#143, Brooke's review of PR
  #150). With rustls compiled in, sqlx's default `sslmode=prefer` tries TLS, unverified,
  on every connection that names no mode; and a URL's `sslmode` overrides `PGSSLMODE`,
  so the deployment's URL must name none (the CNPG app secret's `uri` has no query
  parameters).
- **The image is not OpenSSL-free** (#143, #144). The binary links no OpenSSL, but the
  runtime image's `ca-certificates` pulls in Debian's `openssl` package.
- **An NTP name can resolve to an unreachable address first** (#141, Brooke's review of
  PR #149). The client tries every resolved address in turn within the one timeout,
  and clamps a leap second's nanoseconds so the 32-bit fraction cannot overflow.
- **A padded `time_server` would fail every check silently** (#142, Brooke's review of
  PR #153), seen only as a `warn` every 15 minutes, so it is refused at load.
- **A restore must name its database and owner** (#145, Brooke's review of PR #154).
  CloudNativePG defaults `bootstrap.recovery`'s `database` and `owner` to `app`, so a
  restored cluster's app secret would name a database holding none of the data.
- **The rollout** (#146):
  - the object store's secret key is the AWS-style `SECRET_ACCESS_KEY`, and an
    `ExternalSecret` that cannot sync in an early Argo CD wave holds back every later
    wave;
  - barman-cloud must be given the store's region, or the store answers
    `400 Bad Request` and WAL archiving fails;
  - a cluster that forces every Service to `RequireDualStack` keeps an app with
    `PreferDualStack` out of sync, so the Service sets no `ipFamilyPolicy`;
  - `kubectl cnpg` takes its flags after the plugin's name.
- **The restore drill's checksum** (#147, Brooke's review of PR #156) orders by
  `catalog_id, path`, includes `catalog_id` and uses `convert_to(..., 'UTF8')`, so it is
  deterministic across catalogs and survives a backslash in a path; it holds only while
  every write is held.

Plan corrections (each a dated `Corrected` note in the plan):

- **#140 (StillLinked slash):** "every path a tool returns" narrowed to "as tool
  results (`touched`, `message`) and `Conflict` write them"; the other variants' paths
  are recorded, unchanged, as a follow-up (Brooke's review of PR #152).
- **#141 (ntp):** the plan's code is the merged file; the module doc names `from_ntp`
  in plain backticks, since a public doc linking a private item fails `cargo doc`
  with `-D warnings`; every resolved address is tried, a leap second is clamped, and
  three more tests (12) (Brooke's review of PR #149).
- **#142 (clock check):** an existing healthz test's body gains `"clock": null`; the
  config test's unknown key becomes `a_later_key`; module docs name the clock check;
  then a padded `time_server` is refused and `a_failed_check_records_why` is renamed
  `a_failed_check_records_no_offset` (Brooke's review of PR #153).
- **#143 (TLS):** the refusal test requires `UnknownIssuer`; the `Cargo.toml` comment
  and Decision 8 say the binary, not the image, has no OpenSSL, and that `prefer` now
  tries TLS; a URL's `sslmode` overrides `PGSSLMODE`, and the rollout's TLS check
  confirms the `uri` names none (Brooke's review of PR #150).
- **#144 (image):** the Dockerfile's comment no longer says "no OpenSSL".
- **#145 (operator docs):** the Deployment sets `OKF_MCP_CONFIG` instead of passing
  `--config`, so `kubectl exec`'d subcommands read the same file; the restore drill's
  recovery gains `database` and `owner` (Brooke's review of PR #154).
- **#146 (rollout):** the config by environment, the secret key name, the region, the
  Service's IP family and the plugin's flag order, as above.
- **#147 (restore drill):** no `Corrected` note: the drill followed Task 8 as #145
  corrected it, and the checksum above went into `docs/operations.md`, not the plan.
- **#148 (wrap-up):** shipped as planned; the design's example `time_server` is now
  `time.example.com`.

### What M8 shipped differently

The M8 plan's "Decisions taken while planning (2026-11-03)" and its dated `Corrected`
notes have the full list; the sections above already describe handles.

- **The plan lost a task in review.** The first draft read drafts through handles in a
  task after writes. Brooke's review of the plan (PR #158) showed that the tests that read
  drafts back would fail in between, so writes, the changeset tools and reads switched
  together in Task 3, and the plan has 7 tasks instead of 8.
- **A missing `changeset` is a tool error, not a protocol error.** The plan expected a
  JSON-RPC `invalid_params` error. rmcp 3.8's tool router turns a parameter error into a
  tool result with `isError: true` and the text ``failed to deserialize parameters:
  missing field `changeset` ``. The write is still refused, as Decision 2 asks.
- **A handle stands in for a `catalog` argument.** A report given a handle and no
  `catalog` runs on the handle's catalog, even when the connection selects other
  catalogs (`ToolContext::report_catalog`). That matches how a `catalog` argument already
  overrides the connection's selection.
- **Writes queued behind a publish or discard are refused.** With labels, such a write
  landed in a new changeset. With handles, the changeset it names is closed, so the write
  is refused with "was published or discarded while this write waited; open a new one".
  This replaces M5's untested `Busy` branch with a tested refusal.
- **Clients never see changeset ids.** Overlay errors and `publish`'s "no longer open"
  refusal name the handle.
- **`list_changesets` lists empty changesets** with an empty `paths` list. The plan's query
  would have returned `{NULL}` for them, so the aggregate is filtered.
- **`UnknownChangeset` is HTTP 404** where the routes report it, like `CatalogNotSelected`.
- **The rollout checks migrations in the database.** The binary doesn't log migrations at
  its default level, so the rollout read `_sqlx_migrations` on the primary.

Plan corrections, by issue (each a dated `Corrected` note in the plan):

- **#160 (error paths):** only `src/error.rs`'s own tests asserted unprefixed error-payload
  paths, so the planned test edits under `tests/` turned out empty.
- **#161 (handles):** `UnknownChangeset` also needed a status in `AppError::status` (404),
  but no `is_internal` arm. `src/overlay.rs`'s hand-built `ChangesetRow` gained `handle`.
  The store test calls `super::open`, because a test helper shadows it, and the context
  tests open their changesets through `open_changeset`.
- **#162 (writes, changeset tools, reads):** the parameter error, the report default
  (`ToolContext::report_catalog`), handles in overlay errors, refused writes queued behind a
  close, `revert` resolving the handle before `apply`, and new test helpers (`testing::open`,
  `open_at`, `changeset_row`). The README's changeset section was rewritten here, ahead of
  #164.
- **#163 (`list_changesets`):** the `FILTER` on the aggregate, the catalogs bound as an
  array, `ListParams { catalog }` and `Listed { changesets }`, a description that names the
  24-hour discard, and the tests placed in `src/mcp/changesets.rs` rather than
  `tests/writes.rs`.
- **#164 (labels removed):** `changesets::open` relies on the column default for the handle;
  `src/store/catalogs.rs`'s test `INSERT`s lost `label`; the schema test checks two open
  changesets per key and the unique handle; `publish`'s refusal names the handle;
  `docs/operations.md` gained a Troubleshooting row for `UnknownChangeset` and closed
  changesets; `list_changesets` sits in the design's read-tool table.
- **#165 (rollout):** the migration check reads `_sqlx_migrations`, since the pod doesn't log
  migrations.

### Questions M5 answered

- **Changeset identity without sessions** (from M4): (catalog, key, label), the label
  from `X-OKF-Changeset`, `?changeset=` or `default`, never the session (M5 Decision 1).
- **Binding a session to its key** (from M4): `http::sessions` records the key that
  opened each `Mcp-Session-Id`; another key gets 404 (Decision 2).
- **Writes beside `catalogs::delete`** (from M3): the catalog row is taken first,
  `FOR KEY SHARE`, by every changeset transaction, so writes and deletes wait for each
  other instead of deadlocking (Decision 3).
- **`install/`, the root `docs/` and `tests/`** (from M3): read-only machinery for every
  write tool (Decision 4).
- **A backfill of the derived columns** (from M3): not in M5, which does not change
  `Derived::of`; the first change to it ships its own backfill (Decision 5).

### Carried into M3 and later

Raised in M2 reviews and filed as issues (label `milestone-3`):

- **#31 Commit times for lint** (done in M3, PR #61): `Loaded::lint` fills
  `CommitTimes` from each document's last revision time; marking the session's
  changeset paths dirty stays for M5 (done in M5 Task 7, PR #111:
  `CommitTimes::with_dirty`). The doc comments that described the git plan
  (`src/okf/analysis/lint.rs` module docs and `CommitTimes::new`,
  `src/okf/workspace.rs`, `src/okf/mod.rs`) no longer describe it; `CommitTimes::new`
  names both sources (`okf.py`'s git, the server's revisions).
- **#32 Snapshot swapping** (done in M3, PR #58): `catalog::CatalogState` holds an
  `RwLock<Arc<Loaded>>`, rebuilt by `refresh` when the catalog's `generation` moves.
- **#33 Mention matcher cache** per snapshot (done in M3, PR #52):
  `Snapshot::mention_matcher` builds it once, lazily.
- **#34 `search` tool description** (done in M4, PR #81): the `tags` filter matches whole
  tags only, while free text matches tags by substring; the tool and parameter
  descriptions say so, and a test checks them.
- **#35 `test-util` for integration tests** (done in M3, PR #48): the in-memory
  workspace is production code and the feature is gone.
- From the M2 plan's "Deliberately deferred" table: cross-catalog search merge (done in
  M4, PR #81: `okf::search::search_catalogs`, best tier first, then catalog order, then
  path); secret refusal on write (M5 Task 5); the no-frontmatter `set_block` error (done in M5 Task 4: `set_frontmatter` refuses such a document). The per-session
  write lock, `core.symlinks=false` clones and `.okf-*.tmp` handling before `git add -A`
  no longer apply: there is no git and no on-disk worktree.

## Out of scope

- Handing the existing git catalogs and the Claude Code setup (the global
  `~/.claude/CLAUDE.md`, hooks, `okf-*` skills, AGENTS.md) over to the server. The server
  is first tested from other harnesses; the cutover is decided once it is complete.
- Removing `okf.py` from the catalog and the catalog template.
- An automated mirror of a catalog to git. Export on request covers it.
- Admin MCP tools (catalog and key management stay subcommands and routes).
- MCP resources and prompts (tools only for now).
- More than one replica. (Corrected, M16, 2026-11-17: several replicas are supported with
  `[redis]`; see `2026-11-17-okf-multi-replica-design.md`.)
