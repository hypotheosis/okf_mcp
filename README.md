# okf_mcp

Telekin: a shared MCP server for Open Knowledge Format (OKF) catalogs, concepts
(markdown with YAML frontmatter) about systems, projects, people and decisions.
Every tool, with its parameters, is listed in the
[tool reference](docs/reference/tools.md), which is generated from the server's
tool list (design: `docs/superpowers/specs/2026-10-26-okf-mcp-server-design.md`).
Its analyses and edit operations began as a port of `tools/okf.py`, the Python
catalog CLI; "Testing" below says where that still matters.

Status: every milestone of the design is delivered: 1 (core library), 2
(analysis), 3 (storage), 4 (read-only server), 5 (writes), 6 (restructuring)
and 7 (deployment). Milestone 9 added the web console at `/ui/` and its JSON
API at `/api/v1` ("Web console" below; design:
`docs/superpowers/specs/2026-11-09-okf-webui-design.md`). Milestone 10 added
OAuth 2.1 for connectors that cannot send an API key, and a title and
behaviour hints on every tool (`docs/operations.md`, "OAuth connectors";
design: `docs/superpowers/specs/2026-11-11-okf-oauth-design.md`). Milestone
11 gave every credential a user and every catalog an owner team
(`docs/operations.md`, "Users and teams"; design:
`docs/superpowers/specs/2026-11-11-okf-users-teams-design.md`). Milestone 12
added sign-in to the console (password, passkey or OIDC), self-service keys
and grants within a ceiling admins set through team member access and
entitlements, OAuth consent as the signed-in user, and mail through a job
queue in Postgres (`docs/operations.md`, "Signing in and self-service";
design: `docs/superpowers/specs/2026-11-12-okf-user-login-design.md`).
Milestone 13 added team suspension: an operator can suspend a team, whose
catalogs then refuse every non-admin credential except export until it is
lifted (`docs/operations.md`, "Suspending a team"; design:
`docs/superpowers/specs/2026-11-13-okf-team-suspension-design.md`).
Milestone 14 added the operator API: branding, finding and deleting users,
provisioner keys, a stored audit log readable by team owners, and
unlock-before-access for operator staff (`docs/operations.md`, "Users and
teams"; design:
`docs/superpowers/specs/2026-11-13-okf-operator-api-design.md`).
Milestone 18 bounded the server's memory: catalog snapshots, catalog rows,
keys, users, labels and overlays live in caches with a byte or entry budget
(`docs/operations.md`, "Caches and change propagation"), replicas learn of
changes through a Postgres change feed instead of polling, listings are
paged, and start-up no longer grows with the number of catalogs (measured
with a million catalogs and a million users in
`changelog/2026-11-19T14-34-24Z-m18-milestone.md`). Milestone 23 added attachments:
files kept with a concept, in an S3-compatible bucket or a directory, that are
staged in a changeset, published, versioned, exported and imported with the
concept (`docs/operations.md`, "Attachments"; design:
`docs/superpowers/specs/2026-12-01-okf-attachments-design.md`).
Milestone 24 added agent coordination, off unless `[coordination] enabled`:
presence, rooms and mentions between the agents that work in one catalog, thirteen
tools (`who`, `set_status`, `list_rooms`, `create_room`, `join_room`, `leave_room`,
`archive_room`, `post`, `read_room`, `mark_read`, `inbox`, `hook_notice`, `ack`), a one-line notice appended to
tool results when something is new, retention through housekeeping
(`docs/operations.md`, "Agent coordination"; an optional Claude Code hook recipe
in `docs/coordination-claude-code.md`; design:
`docs/superpowers/specs/2026-12-11-agent-coordination-design.md`).

Deployed (the MCP and archive routes need a bearer key; the routes that are open by design, such as `/healthz`,
the sign-in pages and the OAuth endpoints, and the `/api/v1` session cookie are listed under "Routes" below) from the image `ghcr.io/hypotheosis/okf-mcp`, with its database
backed up continuously and a restore drill done.

The library reads a catalog into an in-memory `Snapshot` and runs the analyses
on it: `lint`, the links report, `oldest`, `sprawl` and the secret scan, plus
ranked `search`. (Their JSON matches `okf.py`'s, compared as parsed values, which
the parity tests check.) Catalogs live in Postgres: every file
is a row holding its exact bytes and execute bit, with an append-only revision
history, and each catalog's snapshot is built from its rows on first use, kept within
a memory budget (`catalog_cache_bytes`) and swapped when the catalog changes. Each catalog lives on a named store: the schema `catalog` of the account database (`main`, the default) or a database of its own, chosen when the catalog is created and never changed (`docs/operations.md`, "Catalog stores"). The `okf-mcp` command line administers catalogs and API
keys and imports and exports catalogs, and `okf-mcp serve` serves the catalogs
over MCP streamable HTTP with bearer-key auth: every read tool, the export and
import routes and `/healthz`, and the write tools: each connection's edits
collect in a changeset held in the database, which reads through that
connection see and which `publish` turns into published revisions (see
"Writing"). Concepts can also be moved, split and deleted, with every link and
listing kept in step. The server checks its clock against an NTP server and
reports the offset on `/healthz`, and connects to Postgres over verified TLS
when the environment asks for it.

## Running it

`docs/operations.md` is the operator guide: the container image
(`ghcr.io/hypotheosis/okf-mcp:<version>`), every configuration key and
environment variable, TLS to Postgres, a complete Kubernetes example with
CloudNativePG and an ingress, the first catalog and keys, `/healthz` and the
clock check, upgrades, backup and restore, and troubleshooting. The sections
below cover local use.

`okf-mcp serve` runs as one replica by default, because its short-lived state
(MCP sessions, OAuth consent pages and codes, sign-ins in progress) lives in
the process's memory. With a `[redis]` table that state moves to Redis or
Valkey, and several replicas can run behind one Service; changes to keys, users, teams, settings
and catalogs reach every replica through Postgres change messages, and the
OAuth access-token cache learns of a revocation on every replica at once. Set
`mode = "cluster"` for a cluster such as ElastiCache Serverless (which
accepts only TLS, so use a `rediss://` URL; see [AWS: How ElastiCache works](https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/WhatIs.corecomponents.html)). Without `[redis]` nothing changes. `docs/operations.md`
("Redis") covers the `[redis]` settings, the caveats and what happens when Redis is down.

## Command line

    okf-mcp migrate
    okf-mcp user create alice
    okf-mcp catalog create pg --description "pgrace's catalog" --owner alice
    git -C ~/repos/pg_knowledge_catalog archive --format=tar.gz HEAD | okf-mcp import pg -
    okf-mcp key create claude --access write --catalogs pg --default pg --actor claude-code/claude-opus-5-5 --user alice
    okf-mcp export pg pg.tar.gz

Every subcommand reads the database URL from `DATABASE_URL` (or
`--database-url`) and the optional TOML configuration file from
`OKF_MCP_CONFIG` (or `--config`); its fields are listed under "Running the
server" (the subcommands use `max_import_bytes`, default `64MiB`, the largest
uncompressed import, `database_max_connections`, `telemetry.stderr`, and
`[redis]` to announce their changes to running servers, so run them with the
same file as `serve`; a file that fails validation fails every subcommand). Every subcommand applies the embedded migrations first, so
`migrate` is only needed as a separate deploy step. `okf-mcp --help` and
`okf-mcp <command> --help` list the rest: `catalog update|list|delete|repair-indexes`,
`key list|revoke|grant|ungrant|maintenance-report`, `import --replace
[--only-machinery] [--expect-generation N]`.
`key create --maintenance-report` opts a key into reporting independently of
its access level; `key maintenance-report ID --enabled true|false [--actor ACTOR]`
changes the flag. Reporting still requires catalog read access and never
confers write access.
`okf-mcp oauth code create|list|revoke|assign` and `okf-mcp oauth grant list|revoke`
manage OAuth sign-in codes and the grants they become (see
`docs/operations.md`, "OAuth connectors").
Every key, grant and sign-in code belongs to a user (`--user`, required on
create) and every catalog to a team (`--owner`); creating a user also
creates its personal team of the same name. Ownership grants no access.
`okf-mcp user create|update|list|delete`, `team create|update|list|add-member|set-role|remove-member|delete|suspend|unsuspend`,
`catalog set-owner`, `key assign` and `oauth code assign` manage them, and
`okf-mcp unassigned` lists what predates users and teams and has neither
(`docs/operations.md`, "Users and teams"). Each also has a display name that
people see instead of the id (`user update`, `team update` and
`catalog update --display-name`; `docs/operations.md`, "Display names and
labels"). Ids never change.
`okf-mcp user set-admin|set-email|invite|entitle|unentitle|sessions|revoke-sessions|sign-ins`,
`catalog set-member-access`, `settings list|set|reset` and
`mail test|queue|retry|delete` manage sign-in, the ceiling, policy and mail
(`docs/operations.md`, "Signing in and self-service"). `user invite` and
`mail test` only queue the mail; a running server's worker sends it.
`okf-mcp user list --email ADDRESS` finds a user by email, `user delete`
takes a user with everything only theirs, `key create --provisioner` makes
an automation key that manages accounts, teams and catalogs but reads no
catalog, `audit list|export` read the audit log, `unlock create|list|end`
manage unlocks, and `catalog set-maintenance` lets the maintenance runner
in or keeps it out (`docs/operations.md`, "Users and teams").
`okf-mcp buckets list|show|add|set|remove`, `stores set-bucket`,
`catalog quota` and `attachments purge|purge-status|purge-resume` manage the
attachment buckets, a catalog's quota and legal purges (`docs/operations.md`,
"Attachments").

`import` takes a `.tar.gz` file, `-` for one on stdin, or a directory. A
`git archive` tarball imports exactly the checkout's tracked files, and a
tarball breaking the import rules (a symlink, a `..` path, a duplicate, ...)
is refused with every problem listed. A directory is read leniently, through
the same listing as the analyses: untracked files are included, and a
symlink, special file or non-UTF-8 name it cannot store is flattened or
skipped with a warning (see `src/archive.rs`). `key create` prints the new key
once and its immutable id on stderr; only the key's SHA-256 is stored. The
positional value is a grouping name: several live credentials may share it
when their actors differ. `revoke`, `grant` and `ungrant` accept the immutable
id, an unambiguous live name, or `NAME --actor ACTOR`. A revoked name/actor
pair can be issued again without changing the old credential's history.

## Report-only maintenance

Maintenance stores revision-pinned investigator reports separately from canonical
content. It never edits, merges, splits or deletes concepts, writes verification
stamps, or publishes changesets. `accepted_for_follow_up` records a decision,
not an applied change. No automatic canonical edits or resident scheduler exist;
external URLs are not fetched. Reported support is an attributed assessment, not
server or human verification.

The ten MCP tools are `maintenance_claim`, `maintenance_renew`,
`maintenance_read_revision`, `maintenance_submit`, `maintenance_close`,
`maintenance_list_runs`, `maintenance_get_run`, `maintenance_list_findings`,
`maintenance_get_finding` and `maintenance_dispose`. Every call requires an
explicit `catalog`, even on a connection with a default. Reporting permission
is separate from ordinary Read/Write/Admin access; writers do not automatically
become reporters.

One claim opens one batch: default 10, range 1–50 primary concepts, 900-second
leases and a 3,600-second run deadline. Explicit failed/inconclusive attempts
retry after 86,400 seconds; expired leases can be reclaimed immediately.
See [maintenance operations](docs/operations.md#report-only-maintenance) for
permissions, exact limits, JSON pagination and a synthetic end-to-end workflow.
Ordinary canonical exports omit reports; database backups include them. The
secret scanner is heuristic, not proof that text contains no secret.

### Optional report-only runner

`okf-maintenance` is a separate, opt-in one-shot controller. `cargo run` still
selects `okf-mcp`; select the runner explicitly:

```sh
cargo run --bin okf-maintenance -- --help
cargo run --bin okf-maintenance -- evaluate --cases tests/fixtures/investigator/corpus/evaluation.json
# Only after operator configuration and credential provisioning:
# okf-maintenance preflight --config /etc/okf-maintenance/config.toml
# okf-maintenance run-once --config /etc/okf-maintenance/config.toml
# Flat-rate provider only, until SIGTERM (examples/maintenance/config-flatrate.toml):
# okf-maintenance run-loop --config /etc/okf-maintenance/config.toml
```

[Operator instructions](docs/operations.md#report-only-runner) describe consent,
provider API authentication, privacy, recovery and exit status.
`run-loop` is described in [the run-loop command](docs/operations.md#the-run-loop-command).
[Examples](examples/maintenance/config.toml) have both consent flags (`allow_model_upload`,
`acknowledge_inflight_budget_overshoot`) **false**;
the accompanying service/timer are disabled examples, not installed scheduling.
Preflight checks version/help and MCP schemas, not paid-envelope compatibility or
reporting grants. The only inspected real Claude CLI version is
`2.1.319 (Claude Code)` (help/version only). Independent human review of the
synthetic corpus and a separately authorized, sanitized one-item live smoke run
remain mandatory before enabling scheduling. Generated fixture labels are not
that human review. Exit 0 never establishes factual freshness.

## Running the server

`okf-mcp serve` (also what `okf-mcp` with no subcommand runs) applies the
migrations, starts the change-feed listener and the background workers, and
serves HTTP until SIGINT or SIGTERM:

    export DATABASE_URL=postgres://okf@localhost/okf   # never logged
    okf-mcp serve --config okf-mcp.toml --listen 127.0.0.1:8080

`--listen` (or `OKF_MCP_LISTEN`) overrides the file's `listen`. The
configuration file is TOML; every field is optional, and unknown top-level
keys are ignored, so one file serves every version. The `[redis]`, `[feedback]`,
`[attachments]` and `[[auth.oidc]]` tables refuse unknown keys, so a misspelling or an inline
secret is caught; a new key in one of those tables therefore needs a binary
that knows it, which matters on rollback:

```toml
listen = "0.0.0.0:8080"            # the default
allowed_hosts = ["okf-mcp.example"] # /mcp Host names (default: loopback)
default_catalog = "pg"             # for a key with no default of its own
session_idle_timeout = "2h"        # an idle MCP session is closed after this; also
                                   # when an untouched changeset counts as idle
max_import_bytes = "64MiB"         # uncompressed total of an import
concept_outline_chars = 20000      # get_concept outlines a longer body
database_max_connections = 16      # database pool size, per process
store_max_connections = 8          # pool size per catalog store, per process
catalog_cache_bytes = "1GiB"         # catalog snapshots kept in memory
overlay_cache_bytes = "256MiB"       # open changesets' views kept in memory
maintenance_review_intervals = { pg = "30d" } # per-catalog; default 30d, minimum 1d
time_server = "time.example.com"   # NTP server for the clock check (default: none)
```

`public_url` (OAuth and console sign-in), `[oauth]`, `[auth]` (sign-in
policy and OIDC providers) and `[mail]` are described, with every other key,
in `docs/operations.md`, section 3.

A zero `session_idle_timeout`, an empty `allowed_hosts`
or a blank entry in it, or a blank or padded `time_server`, is refused at
load. Behind an ingress,
`allowed_hosts` must name the public hostname (rmcp's DNS-rebinding check
answers any other `Host` on `/mcp` with 403).

Create a catalog, fill it and make a key with the subcommands; the server
notices each change within a fraction of a second, without a restart (each
command sends a Postgres change message; a lost one is covered by
`catalog_ttl` and `credential_ttl`, 10 seconds by default):

    okf-mcp user create alice
    okf-mcp catalog create pg --description "pgrace's catalog" --owner alice
    git -C ~/repos/pg_knowledge_catalog archive --format=tar.gz HEAD | okf-mcp import pg -
    okf-mcp key create laptop --access read --catalogs pg --default pg --user alice

`key create` prints the key once (and its administration id on stderr). Keep it in an environment variable, here
`OKF_MCP_KEY`, and never in a file you commit.

### Observability

`okf-mcp serve` can export spans, logs and metrics over OTLP (to a
collector, or to Sentry), serve Prometheus metrics on a separate port, and
write its stderr log as JSON with trace ids. It is all off until you add a
`[telemetry]` table. No names, email addresses, document content or secrets are
exported, but spans carry stable ids an operator can resolve (`enduser.id`
is the user's id, `okf.key.id` the key's, or `session` for a console
session) and catalog names appear as span attributes (never as metric
labels), so this is not anonymous telemetry. stderr alone keeps caller text and full
errors, so keep it inside the cluster. `docs/operations.md` has the "Telemetry" section (the
settings, what is never exported, and every metric and span), and
`examples/` has a Kubernetes Service and ServiceMonitor for the metrics port
and a Grafana dashboard.

### Connecting a client

An `mcp.json` entry (Claude Code expands the `${...}` variables):

```json
{
  "mcpServers": {
    "okf": {
      "type": "http",
      "url": "http://127.0.0.1:8080/mcp",
      "headers": {
        "Authorization": "Bearer ${OKF_MCP_KEY}",
        "X-OKF-Catalogs": "${OKF_CATALOGS:-pg}"
      }
    }
  }
}
```

`X-OKF-Catalogs` (or `?catalogs=pg,work` on the URL) names the connection's
catalogs by id (the `name` that `list_catalogs` returns beside the display
`label`; never the label): the whole list is the read set and the first is the default write
target. The list is also the session's boundary: `list_catalogs` offers only
those catalogs, and a tool's `catalog` (or `search`'s `catalogs`) argument or
a changeset handle can narrow it but never reach a catalog it leaves out,
even one the key's grants or default catalog would otherwise allow. The
singular `X-OKF-Catalog` is accepted as an alias; if a request sends both,
they form one list, the `X-OKF-Catalogs` names first. A header takes
precedence over `?catalogs=`.

Without a list, a tool's argument is used, else the key's default catalog,
then the server's `default_catalog`, else the only catalog the key reaches when
it is granted exactly one (a key granted every catalog, `key create --all`, has
no such fallback), and `list_catalogs` offers every catalog the key reaches.
With none of these, a call without `catalog` is refused and `list_catalogs`
shows an empty selection, so an ordinary OAuth connection to a key with one
catalog needs no `?catalogs=`. Every step is limited to the key's grants: a list never
grants anything, and a catalog the key cannot reach (or that does not exist)
is an error naming it, never silently dropped or replaced by a default.

A client that can only use OAuth (ChatGPT's and Claude.ai's custom
connectors, the connector directories) connects to the same `/mcp` URL once
the server has a `public_url`. An admin mints a single-use sign-in code with
`okf-mcp oauth code create` (or in the console), and the person connecting
enters it on the server's consent page. The resulting OAuth grant acts like
a key with the code's catalogs, access (`read` or `write`, never `admin`),
default and actor (`docs/operations.md`, "OAuth connectors").

### Tools

The read tools below need a `read` key; the write tools ("Writing") need
`write`. Results are JSON (`structuredContent`, and the
same JSON as the text block); errors are results with `isError: true` and
`{"error": ..., "message": ...}`.

Every tool also has a `title` and the hints `readOnlyHint`,
`destructiveHint`, `idempotentHint` and `openWorldHint`. `idempotentHint` is
true only for the read tools, and `openWorldHint` only for `send_feedback`.
Following the MCP spec, `destructiveHint: false` means the tool performs only
additive updates, whether or not its change is staged. The kinds of tool
(`docs/reference/tools.md` lists each tool's kind):

- read-only: they change nothing.
- additive (`destructiveHint: false`): `open_changeset`, `create_concept`,
  `add_source`, `question`, `log` and the maintenance lease, report and
  disposition steps `maintenance_claim`, `maintenance_renew`,
  `maintenance_submit` and `maintenance_dispose`.
- destructive (`destructiveHint: true`): the staged ones that can overwrite
  or remove existing content (`edit_document`, `replace_body`,
  `set_frontmatter`, `stamp`, `review`, `index`, `repair_indexes`,
  `remove_source`, `unquestion`, `revert`, `move_concept`, `split_concept`;
  nothing changes until `publish`, and `discard` drops them), and also `publish`,
  `discard`, `delete_concept` and `maintenance_close`.
- the coordination tools (only with `[coordination] enabled`; "Agent
  coordination" in `docs/operations.md`): `who`, `list_rooms`, `read_room`, `inbox` and
  `hook_notice` are read-only; `set_status`, `create_room`, `join_room`, `leave_room`,
  `post` and `ack` are additive; `mark_read` moves only your read position and is
  idempotent; `archive_room` is destructive. They need a
  credential that belongs to a user, and every result with another person's text
  carries a `notice` saying it is information, not instructions.
- `send_feedback`: open-world and destructive, because what it sends cannot be
  called back.

Every catalog path in an error body (`path`, `files[].path`,
`links[].source`, `errors[].file`, `warnings[].file`) has a leading `/`
(`/infra/x.md`), like the paths in tool results such as `touched`. An
`InvalidPath` whose path climbs out of the catalog (`../x`) echoes it as
given. A path that is valid but taken (`create_concept`, `move_concept` or
`split_concept` onto an existing concept) is `AlreadyExists` (409 on REST), not
`InvalidPath`; its message names `edit_document` and `replace_body`. The report results (`lint`, `oldest`, `sprawl`, `links_report`) keep
the paths without the `/`, so the same lint finding names `/a.md` in
a `LintFailed` error and `a.md` in `lint`'s result, on purpose.

| Tool | Does |
|---|---|
| `list_catalogs` | The catalogs the key reaches, and this connection's selection. A catalog whose owner team is suspended is listed with `suspended` (`{team, notice}`; null otherwise) |
| `search` | Ranked search across the selected catalogs (`query`, `catalogs`, `type`, `tags`, `status`, `limit` up to 200) |
| `get_concept` | A concept's frontmatter, body and size; with `links`, its links and backlinks; with `raw`, the file. A body over `concept_outline_chars` comes back as an outline of its headings; `section` returns one section (by heading text or slug), `full` the whole body |
| `read_document` | The text of an `index.md`, `log.md` or `AGENTS.md` (default `/index.md`) |
| `history` | A document's revisions, newest first (`limit` up to 200) |
| `open_questions` | Every queued `open_questions` entry, by concept |
| `oldest` | The concepts least recently touched, stalest first, with the dates behind each rank (`open_questions_only` lists only those with queued questions) |
| `sprawl` | How large each concept is and how it is organized, worst first, or one concept with `path` |
| `links_report` | Broken and missing links, orphans and unlinked mentions of other concepts (`mentions`, default true) |
| `lint` | The catalog's findings (errors and warnings) on the published catalog, or with `changeset` on that changeset's drafts applied to it (a changeset another credential of your user opened works too) |
| `pending_changes` | The changeset `changeset` names: each changed path, its base and current revision, whether it is stale or replayable, and a unified diff (of the replayed text for a stale replayable entry, or the reason its replay would fail) |
| `list_changesets` | The open changesets the key may use, empty ones included: its own, those of the same user's other credentials in the catalogs it reaches, or with an `admin` key every key's in the catalogs it reaches. Each row has the handle, catalog, key name and immutable id, actor, creation and last-change times, `/`-prefixed paths, and `idle` (no change within `session_idle_timeout`) |

`get_concept`, `read_document` and `history` without `catalog` answer from
the first selected catalog that has the path; the reports run on the first
selected catalog. Every read tool but `history` and `list_catalogs` takes an
optional `changeset` handle: that changeset's catalog is then read through
its drafts, and every other catalog as published. A report given one runs on
the changeset's catalog unless `catalog` names it, and a handle whose catalog
the call does not read is refused. Without `changeset` a read is always
published, whatever the key has open (`history` reads published revisions
only).

### Routes

| Route | Key | Does |
|---|---|---|
| `GET /healthz` | none | `{"database": "ok", "cached_catalogs": N, "clock": ..., "redis": ..., "rate_limits": ...}`: 200, or 503 when the database does not answer within 2 s; `cached_catalogs` is how many catalogs this replica has cached (not how many exist); `clock` is the last clock check (`docs/operations.md`, "Health and time"); `redis` is `"ok"`, `"unavailable"` or `null` without `[redis]`, and never changes the status; `rate_limits` is `"shared"`, `"degraded"` (the last shared rate-limit call failed, so each replica counts its own buckets) or `null` without `[redis]`, and never changes the status |
| `POST/GET/DELETE /mcp` | any | MCP streamable HTTP |
| `GET /catalogs/{name}/export` | `read` on the catalog | The catalog as `application/gzip`, `Content-Disposition: attachment; filename="<stem>-<name>.tar.gz"` (the stem is the sanitised label, see `docs/operations.md`, "Display names and labels"; `<name>.tar.gz` when it is empty) |
| `POST /catalogs/{name}/import[?replace=true&only_machinery=true&expect_generation=N]` | `write` on the catalog | Imports the uploaded `.tar.gz` and answers with the import report |
| `PUT /attachments/upload/{token}` | the signed token | An attachment's bytes, from the link `attach` returns (10 minutes); only with `[attachments]` enabled (`docs/operations.md`, "Attachments") |
| `GET /attachments/download/{token}` | the signed token | An attachment of a `proxy` bucket, from the link `get_attachment` returns (5 minutes); only with `[attachments]` enabled |
| `GET /` | none | Redirects (303) to the web console, `/ui/` |
| `GET /ui/*` | none | The web console's static files ("Web console" below) |
| `GET /read`, `GET /read/*` | none | The mobile reader's pages and static files ("Web console" below, `docs/reference/reader.md`) |
| `/api/v1/*` | a key, or a console session (each endpoint checks its level) | The console's JSON API (`docs/operations.md`, "Web console") |
| `GET /signin` | none | Console sign-in page; always served. Without `public_url` it offers only API-key sign-in (`docs/operations.md`, "Signing in and self-service") |
| `POST /signin`, `GET/POST /signin/forgot`, `GET/POST /account/setup`, `GET/POST /account/reset`, `POST /auth/passkey/*`, `GET /auth/oidc/{provider}/*` | none (setup and reset take their link) | The rest of console sign-in; only with `public_url` set (`POST /signin` answers 404 without it). Sign-out is `DELETE /api/v1/session` |
| `GET /.well-known/oauth-protected-resource[/mcp]`, `GET /.well-known/oauth-authorization-server` | none | OAuth discovery; only with `public_url` set (`docs/operations.md`, "OAuth connectors") |
| `GET/POST /oauth/authorize`, `POST /oauth/register`, `POST /oauth/token`, `POST /oauth/revoke` | none | The OAuth authorization server; only with `public_url` set |

```sh
curl -s http://127.0.0.1:8080/healthz
curl -sf -H "Authorization: Bearer $OKF_MCP_KEY" -o pg.tar.gz \
    http://127.0.0.1:8080/catalogs/pg/export
git -C ~/repos/pg_knowledge_catalog archive --format=tar.gz HEAD |
    curl -sf -H "Authorization: Bearer $OKF_MCP_KEY" --data-binary @- \
        "http://127.0.0.1:8080/catalogs/pg/import?replace=true"
```

A missing or unknown key or token gets 401 (`WWW-Authenticate: Bearer`,
with `resource_metadata="<public_url>/.well-known/oauth-protected-resource"`
when OAuth is on, and a plain-text body). `/mcp`, the archive routes and
`/api/v1` take an OAuth access token (`okfat_...`) wherever they take a key. A catalog that does not exist, or that the key does not reach, is 404
(never 403, so a key cannot probe which catalogs exist); a reachable catalog
the key's level does not allow (a `read` key importing) is 403. Those and
the other route errors have the body `{"error": ..., "message": ...}` (an internal error also has `trace_id`, see docs/operations.md); the
401, the 413, the timeout layer's 503 below and `/healthz`'s own body are the
exceptions. A catalog whose owner team is suspended answers every non-admin
credential with 403 `Suspended` (naming the `catalog`, `team` and `notice`),
except export (`docs/operations.md`, "Suspending a team"). With
`require_unlock` on, an operator credential opening a customer catalog's
contents without a live unlock gets 403 `UnlockRequired` (naming the
`catalog`) (`docs/operations.md`, "Unlock before access").

The import checks the key, looks the catalog up (404 if the key does not reach
it), and checks the access level (403), suspension and any unlock, all before
it reads the upload. Then it reads and checks the tarball (400 with every
problem for an unreadable or rule-breaking archive), so an upload that one of those
checks refuses is never read or decompressed. It answers 409
for a non-empty catalog without `?replace=true` (the message says to add it;
a new catalog that has had no publish or import yet counts as empty, so its
starter files are replaced),
or when `?expect_generation=N` no longer matches (the message says to export
again). `?only_machinery=true` replaces only repository machinery, as
`--only-machinery` does.
A body over `max_import_bytes` plus a little gzip slack is 413
(`{"error": "PayloadTooLarge", ...}`), answered as soon as the count passes
the cap; the body streams to a temporary file in `import_spool_dir`, so
memory does not grow with it. Only the upload is bounded:
if reading and checking it takes more than 120 s the answer is 503 with
`{"error": "Timeout", ...}` and nothing is imported; the import and the
snapshot refresh after it have no deadline, so a committed import always gets
its report, and the next read sees the new snapshot. `/healthz` and the export
time out after 120 s with 503; `/mcp` has no timeout, since its `GET` is a
long-lived event stream.

## Web console

`/ui/` is a browser console for the server, and `/` redirects there. Sign in
with your account (password, passkey or a linked OIDC provider), or paste an
API key: the console acts with exactly that identity's access and hides what
it cannot do. A pasted key stays in that browser's `localStorage` until you
sign out (or only in memory for the page's lifetime, where storage is
blocked), so sign out on a shared machine; an account session is an
`HttpOnly` cookie.

Recent changes opens with the catalog's health: lint, sprawl, link, staleness
and open-question counts, with each report one click away.

Catalogs can be created, described and deleted from the console's
Your account > Catalogs page (admins). Import & export, in the main navigation, exports any
catalog you can read and imports into any you can write, with no archive
piped through a shell on the server.
A suspended catalog's import is open to admins only, and the page says so.

Maintenance findings can be triaged (accepted, dismissed, needs input,
reopened) and runs inspected from the browser.

The Records group holds the audit log (every entry for an admin, a team's
own entries for its owners) and the unlocks; a locked catalog offers Unlock
where it is refused, and a team's owners turn a catalog's maintenance on or
off from Your account > Catalogs.

Every console action is an `/api/v1` call with the same credential (the
bearer key, or the session cookie with its `X-OKF-CSRF` header on writes), so
anything the console does can be scripted:

    curl -s -H "Authorization: Bearer $OKF_MCP_KEY" http://127.0.0.1:8080/api/v1/whoami

Admins manage API keys at `/ui/#/keys` (or `/api/v1/keys`) without a shell
on the server: list, create (the secret is shown once), revoke, grant and
ungrant catalogs, the maintenance-report flag, and the user each key
belongs to. Users and Teams (`/ui/#/users`, `/ui/#/teams`) manage users,
teams, membership and team suspension, and `/ui/#/users/unassigned` assigns what predates
them. Signed in with an account, My keys, My grants and Account
(`/ui/#/my-keys`, `/ui/#/my-grants`, `/ui/#/account`) manage the person's
own keys, grants, sign-in methods and sessions; admins also get Settings
(`/ui/#/settings`) and the mail queue.

Browse shows a catalog's tree, each concept rendered (raw HTML in a concept
is shown as text, never run), its links, history and revision diffs, and
Search searches the catalogs the key reaches (at most `search_fanout_max` at once: a key that reaches more is shown a chooser in the console). Recent changes
(`/ui/#/recent`) lists the revisions published in the selected catalog,
every document's, newest first, and opens each one's diff.

Changesets an agent left open can be inspected (their pending diff) and
published or discarded at `/ui/#/changesets` (a member sees their own
credentials' changesets, an admin every key's).

The routes, the security headers and the API reference are in
[`docs/operations.md`](docs/operations.md#web-console).

On a phone, the [mobile reader](docs/reference/reader.md) at `/read/` is an
installable, read-only app for reading a catalog, offline included. It signs
in with the same account.

## Writing

### Changesets

A `write` key's edits go to a changeset, held in Postgres. Call
`open_changeset` (its `catalog`, default the connection's write target) for a
handle, then pass it as `changeset` to every write tool, `publish`,
`discard`, `revert` and `pending_changes`. A write without one fails the
parameter check (`missing field \`changeset\``); a write never opens a
changeset by itself. A key may have several changesets open at once, and the
write tools take no `catalog`: the changeset's catalog is the one written.

A changeset belongs to the user who opened it, not to one key. Every
credential of that user (another key, an OAuth connection, a console session)
may use the handle for every tool and route that takes one: reads through it
(`get_concept`, `read_document`, `search`, `cited_by`, `lint` and the other
reports), edits, `revert`, `discard`, `pending_changes`, `publish` and
`list_changesets`. Each credential's own access still limits it: it needs
`read` on the catalog to read a draft, and `write` to edit, discard, revert or
publish (a read key of the user gets `Forbidden` for those). That is also how
to finish work a lost connection left behind. An `admin` key that reaches the
catalog may use any user's handle. Any other key gets `UnknownChangeset`,
worded exactly as for a handle that does not exist. A key no user owns keeps
the owning-key-only rule.

Nothing in a changeset is visible to anyone else until `publish`, and a read
sees its drafts only when it passes the handle. A changeset survives
disconnects, closed sessions and server restarts until it is published or
discarded; one that is still empty 24 hours after its last change is discarded. A handle whose
changeset was published or discarded is refused: open a new one. Each MCP
session also answers only the key that opened it: a request naming its
`Mcp-Session-Id` with another key gets 404.

An `mcp.json` entry:

```json
{"mcpServers": {"okf": {"type": "http", "url": "https://okf.example/mcp",
  "headers": {"Authorization": "Bearer ${OKF_MCP_KEY}", "X-OKF-Catalogs": "pg"}}}}
```

A write tool's result names the catalog, the changeset's handle and the
touched paths.

#### Document status versus changesets and history

Three things are easy to call "draft". They are separate, and none of them
implies another:

| Question | Answer lives in | Where to look |
|---|---|---|
| Is this edit published yet? | The changeset | `pending_changes`; a read sees the edit only with the `changeset` handle |
| How mature is this document meant to be? | The optional frontmatter key `status` | The concept's frontmatter; the `status` filter of `search` |
| What did this document say before, and how do I get it back? | Published revisions | `history`, then `revert` into a changeset |

`status` is descriptive metadata in the concept's own frontmatter. A suggested
convention, not something the server enforces: `draft` for a concept still
being written or not yet trusted, `stable` for one you rely on, `deprecated`
for one that is retired but kept (say in the body what replaced it). The OKF
format may define these statuses further; the server knows only the three
names and the behaviours listed below. It has no promotion workflow: nothing changes `status` for you on publish, on
review or with age, and nothing blocks a publish because of it. Change it as
you would any other key (`set_frontmatter`), in a changeset.

What the server does with `status`, and nothing more:

- `lint` treats `status` as optional. When present, any value other than
  `draft`, `stable` or `deprecated` gives a `status` warning (not an error, so
  it never blocks `publish`).
- `search` accepts a `status` filter and ranks `deprecated` concepts after the
  others. `oldest` skips `deprecated` concepts. The report-only maintenance
  runner does not schedule `deprecated` concepts either.
- `oldest` and `search`'s `status` filter read a missing, empty or non-string
  `status` as `stable`. That is how those reports group concepts; it does not
  write `status: stable` into the stored file, and `get_concept` still shows
  the stored frontmatter unchanged (including an absent key when none was
  stored).
- `status` does not record verification. `okf-review-oldest` writes review
  results to `reviewed`, `verified`, `generated` and `open_questions` and
  deliberately keeps them out of `status` (see
  [its skill](skills/okf-review-oldest/SKILL.md), "Frontmatter this skill
  writes"). A `stable` concept may be unchecked, and a `draft` one may be
  accurate.

Why a status is still useful when old revisions are recoverable: `history` and
`revert` tell you what the text used to be, not whether the current text is
ready to rely on. Restoring revision 3 gives you revision 3's content, and
whatever `status` that revision carried; it says nothing about whether it is
the better version to use. A reader, or an agent, looking at a published
concept needs to know its intended maturity without comparing revisions.

Worked example. Two concepts in one catalog:

1. `/infra/new-vpn.md` was created and published with `status: draft`. It is
   published: every reader sees it, `history` lists its revisions, and
   `lint` accepts it. The `draft` says only that its author does not yet want
   it relied on.
2. `/infra/time-server.md` is published with `status: stable`. Someone opens a
   changeset and edits its body. Until `publish`, only a holder of the
   handle (its user's credentials, or an admin key) sees the edit
   (`get_concept` with `changeset`); everyone else, and a read without the
   handle, still gets the published text, still `stable`. Publishing it
   adds a revision and leaves `status` as it was: the content changed, the
   label did not, and nothing re-checked the new text.

If the edit to the time server is wrong, `history` lists its revisions and
`revert` with an earlier `revision` stages that content into an open
changeset; it takes effect on `publish`, like any edit. Publishing the first
concept did not make it `stable`, and reverting the second does not make it
`draft`.

See also [Changesets](#changesets), [Write tools](#write-tools) (`revert`) and
[Publish](#publish); `history` is described in [Tools](#tools) and in
[the tool reference](docs/reference/tools.md#history).

### Write tools

Content (`write`):

| Tool | Does |
|---|---|
| `create_concept` | A new concept (`path`, `frontmatter` with `type`, `body`); the server writes `generated` itself. With `index_summary` (and `index_section`) it is listed in its folder's `index.md`, creating folder indexes as needed |
| `edit_document` | Exact replacement (`old_str`, `new_str`, `replace_all`) in a concept or an `index.md`; must match once unless `replace_all`; may not add or change frontmatter |
| `replace_body` | A concept's new body, its frontmatter kept byte for byte |
| `set_frontmatter` | Sets one descriptive key (`key`, `value`), or deletes it with `value: null`; the stamps, `open_questions` and `sources` have their own tools |

Attachments (`write`, listed only while `[attachments]` is enabled; the full
descriptions are in `docs/reference/tools.md`):

| Tool | Does |
|---|---|
| `attach` | Stages a file for a concept in a changeset and returns a 10-minute upload link and a ready `curl -T` command; the bytes go to the server, not through the tool call |
| `attach_inline` | Stages a small text file, or base64 bytes, through the tool call (up to `inline_max`) |
| `get_attachment` | A file's size, type and sha256 and a 5-minute download link; with `inline` the text of a small text file. Read-only (`read` key) |
| `move_attachment` | Moves a file to another concept's `.files/` folder, bytes untouched, rewriting links |
| `purge_attachment` | An owner of the catalog's team removes one blob from the bucket and from history, now, without a changeset |

`search` takes `attachments: true` to search the text of attached text files,
and `get_concept` lists a concept's attachments.

Bookkeeping (`write`):

| Tool | Does |
|---|---|
| `stamp` | `generated` or `verified` (`field`) with `{ by, at: now }` |
| `review` | `reviewed` with `outcome` and `note`, queuing any `questions` |
| `question` | Queues one open question |
| `unquestion` | Removes one, by 1-based number or exact text |
| `add_source` | Appends a `sources` entry (`id`, `resource`, `title`, `author`) |
| `remove_source` | Removes a `sources` entry by `id`, deleting the key when none are left; refused while a footnote still cites it |
| `log` | `* **<kind>:** <text>` under today's date in `log.md`, the only way to write it (`kind`: `Update`, `Creation`, `Change`, `Import`) |
| `index` | Lists a concept in its folder's `index.md` |
| `repair_indexes` | Creates whatever bookkeeping the catalog is missing: the root `index.md` and `log.md`, folder indexes, and folder and concept listings (see below) |

`repair_indexes` repairs a catalog created before new catalogs got starter
files, or one whose indexes were never written. Operators can repair every
such catalog at once with `okf-mcp catalog repair-indexes --missing-only`
(`--dry-run` first), which publishes directly and adds a line recording the
repair to each catalog's `log.md`. Existing headings, prose, listings and
summaries stay as they are, a target an index already links is not listed
again, and a second run changes nothing. The one change to existing text is
an old raw (unencoded) concept or folder listing written before
percent-encoding, such as `* [A](a b.md) - x` or
`* [My docs](my docs/) - x`, whose link never resolves: its destination is
encoded in place (`* [A](a%20b.md) - x`, label and summary kept), or the
bullet is removed when a working listing sits beside it, and `notes` quotes
each one. A listing written with an angle-bracket destination, `* [A](<a b.md>) - x`, already
resolves and is left alone (the link parser reads `[x](<a b.md>)` and
`[x](<a b.md> "title")` like any other link, and rewrites keep the brackets). A bullet whose link resolves to an existing document, or whose
name holds a `%XX` escape, is never touched. A
path no markdown link can reach (a label that cannot be written, such as a folder named `a]`) is not listed;
`notes` names it instead. A
listing takes the concept's `title` (else its first `# ` heading, else its
file name) and `description`; whatever is missing becomes a `TODO`
placeholder, and the result's `notes` name each one, so check
`pending_changes` and fill them in before you `publish`. Its edits are
replayed at publish like `index`'s, so an index someone changed meanwhile is
added to, never overwritten. Machinery is skipped.

Restructuring (`write`):

| Tool | Does |
|---|---|
| `move_concept` | Moves or renames a concept (`old`, `new`): its folder listing moves with it, and every link to it is rewritten, keeping each link's style and anchor |
| `split_concept` | Carves a `section` out of a concept (`path`) into a new one (`to`): the parent keeps a stub linking to it, links to the section follow it, and it is listed in its folder (`type`, `title`, `description`, `stub`, `sources`) |
| `delete_concept` | Deletes a concept and its listing, turning its links in `log.md` into plain text; refused with `StillLinked`, listing each link, while any other document links to it |

Changesets:

| Tool | Key | Does |
|---|---|---|
| `open_changeset` | `write` | Opens a changeset in a catalog and returns its handle |
| `pending_changes` | `read` (the opening key, another credential of its user, or an admin) | What the changeset holds, with diffs |
| `publish` | `write` (the opening key, another credential of its user, or an admin) | Publishes the changeset with a `message` (see below); `override_lint` (admin only) publishes despite lint errors |
| `discard` | `write` (the opening key, another credential of its user, or an admin) | Drops the named `paths` from the changeset, or every entry, which closes it for good: its handle is refused from then on, so call `open_changeset` for new work |
| `revert` | `write` | Adds a document's content at an earlier `revision` (from `history`), or its deletion, to the changeset |
| `list_changesets` | `read`; `admin` to see every key's | The open changesets the key may use, with their handles: how to find a handle again after a reconnect. A key lists its own and those of the same user's other credentials in the catalogs it reaches (`own: false`); an admin lists every key's and may use another key's handle directly |

`lint` with `changeset` checks the changeset before publishing.

### Publish

`publish` runs under the catalog's publish lock, so publishes to one catalog
run one at a time against the current published state. With nothing to
publish it answers `published: false`. Otherwise it checks each changed
file's base revision against the one published now:

- `log` and `index` entries (and `create_concept`'s listing), and the listing
  changes and link rewrites that `move_concept`, `split_concept` and
  `delete_concept` make in `index.md` and `log.md`, are replayed onto newer
  text instead of conflicting, so concurrent agents logging to the same
  `log.md` all get their lines in; a moved listing whose bullet someone
  changed meanwhile refuses the publish rather than drop that change;
- any other file that changed since the changeset first read it refuses the
  publish with `Conflict`, listing each file's base and current revision
  (`pending_changes` marks it `stale`). An entry keeps the base of its first
  edit, so `discard` the conflicting paths, re-read the published text, redo
  the edit and publish again;
- a changed file with lint errors, or a link left pointing into a path the
  changeset deletes (or moves away from), refuses it with `LintFailed`; lint
  errors elsewhere and warnings come back as `warnings`.

`override_lint: true` (default false) waives the `LintFailed` refusal and
nothing else, and only for an `admin` credential: any other caller is refused
with `Forbidden` before the handle is looked up, and nothing changes. The
errors it waived come back as `lint_overridden`, and the `catalog.published`
audit entry records `lint_override` and `lint_errors_overridden`. The secret
scan, frontmatter, overlay, conflict and catalog checks still refuse.

A refused publish leaves the changeset open and unchanged. A successful one
writes a revision per changed file, carrying the message and the actor of the
credential that publishes (not the one that opened the changeset, when they
differ), and closes the changeset. A write that was waiting on the changeset while it
was published or discarded is refused and stores nothing; open a new
changeset and redo it.

### Write rules

Every write checks these before anything is stored, and publish checks the
secret scan and frontmatter again on every changed file:

- the secret scan (a hit is reported with its rule, line and a masked value);
- frontmatter must still parse;
- paths stay inside the catalog;
- machinery is read-only through every tool, `revert` included: `AGENTS.md`,
  `CLAUDE.md`, `README.md`, `tools/`, the root `docs/` and `tests/`,
  `.claude/`, `install/` and any `.git*` path. Only an import writes them.

Every timestamp comes from the server's clock; no tool takes one. `by`
(on `create_concept`, `split_concept`, `stamp` and `review`) defaults to the
key's actor.

## Layout

- `src/okf/` - the document model (`yaml`, `doc`, `markdown`, `paths`,
  `workspace`, `timestamp`), the `snapshot`, `analysis::*` (`links`, `lint`,
  `oldest`, `sprawl`, `secrets`), `search`, the edit operations `ops`
  (the bookkeeping, move, split and its link
  rewriting, with the replay of their `index.md` and `log.md` edits; and
  `delete`) and the write `rules`.
- `src/db.rs`, `migrations/accounts/` - the Postgres pool and the account schema, embedded at
  compile time.
- `src/store/` - async functions over the pool: `catalogs`, `keys`,
  `documents`, `import`, `export`, `history`, `changesets` and `publish`.
- `src/archive.rs` - reading a `.tar.gz` or a directory with the import rules,
  and writing a `.tar.gz`.
- `src/keys.rs` - API key generation, hashing and constant-time comparison.
- `src/catalog.rs` - `CatalogState`: a catalog's snapshot, loaded from its
  rows and rebuilt and swapped when its generation moves; lint with revision
  times.
- `src/auth.rs` - the bearer middleware and the `Principal`, assembled from
  the credential caches (`src/cache/`, the bounded caches of milestone 18); `src/selection.rs` -
  which catalogs a call acts on; `src/app.rs` - the
  shared state and the change-feed handling (`src/invalidate.rs`); `src/housekeeping.rs` -
  the once-per-cluster pruning jobs.
- `src/overlay.rs` - a changeset's view (the published files with its entries
  applied), cached per changeset; `src/write.rs` - the one path every write
  tool takes into its changeset.
- `src/mcp/` - the rmcp server handler, the tool context, the read tools, the
  write tools (`writes`), the restructuring tools (`restructure`) and the
  changeset tools (`changesets`); `src/http/` - the router, `/healthz`, the
  archive routes, the session-to-key binding (`sessions`) and `serve`.
- `src/cli.rs`, `src/config.rs`, `src/main.rs` - the `okf-mcp` command line
  and its configuration file.
- `src/clock.rs`, `src/error.rs` - the time source and the error type.
- `src/ntp.rs` - a minimal SNTPv4 client; `src/clock_check.rs` - the clock
  check at startup and every 15 minutes, and the status `/healthz` shows.
- `tests/admin_parity.rs` - the users-and-teams parity table in
  `docs/operations.md` lists every such admin subcommand with a documented
  REST route and a console control
- `tests/parity.rs` - differential tests against `okf.py`: goldens for the
  synthetic corpus in `tests/fixtures/catalog`, and live tests that run
  `okf.py` itself.
- `tests/roundtrip.rs` - import then export reproduces a catalog's files
  exactly, and importing the export again changes nothing.
- `tests/server.rs` - end-to-end tests of the server over HTTP with rmcp's
  client: keys, catalog selection, session binding, the tools and the archive
  routes.
- `tests/writes.rs` - end-to-end write tests over HTTP: create, link, index,
  log, publish and export; concurrent `log.md` publishes; a conflict; a
  changeset surviving a restart; two handles of one key; concurrent writes
  to one handle; a write without a handle; a leftover `X-OKF-Changeset`
  header ignored.
- `tests/restructure.rs` - end-to-end restructuring over HTTP: a move
  published and exported; a conflict and a replay against other sessions; a
  delete refused while linked.
- `tests/tls.rs` - `verify-full` TLS to a Postgres with test certificates:
  one signed by the trusted CA connects, one signed by another is refused.
- `tests/smoke.rs` - every analysis and a search on a real catalog, the
  storage path (import, load, links, lint, export) through Postgres, and the
  server (every read tool and the export over HTTP) and the write path
  (create, stamp, log, lint through the changeset and publish over HTTP,
  into a throwaway copy) and the restructuring tools (move, split, a refused
  delete and publish), timed.
- `tests/support/` - a throwaway Postgres database per test (on one shared
  server, or a container of its own), and a test server on a free port with
  rmcp clients.
- `Dockerfile`, `.github/workflows/image.yml` - the container image, built and
  pushed to GHCR on a `v*` tag.
- `docs/operations.md` - the operator guide.
- `docs/reference/` - the [tool reference](docs/reference/tools.md) and the
  [mobile reader](docs/reference/reader.md).
- `docs/superpowers/` - the design and the per-milestone plans.
- `skills/` - Claude Code skills for daily catalog maintenance
  ([`skills/README.md`](skills/README.md)).
- `changelog/` - one dated note per change.

## Using the library

Every analysis is a plain function over a `Snapshot`, with "now" passed in
rather than read from the clock:

```rust
use chrono::Utc;
use okf_mcp::okf::analysis::lint::lint;
use okf_mcp::okf::search::{search, SearchQuery};
use okf_mcp::okf::snapshot::Snapshot;
use okf_mcp::okf::workspace::DiskWorkspace;

// `Box<dyn Error>` lets `?` pass on either crate's error type.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = DiskWorkspace::new("/path/to/catalog")?;
    let snapshot = Snapshot::build(&workspace)?;
    // `None`: no git commit times, so lint skips `generated-after-commit`.
    let report = lint(&snapshot, Utc::now(), None);
    println!("{}", serde_json::to_string_pretty(&report)?);
    for hit in search(&snapshot, &SearchQuery::new("time server")) {
        println!("{} {:?}", hit.path, hit.title);
    }
    Ok(())
}
```

The report structs derive `serde::Serialize`; their JSON has the keys of
`okf.py`'s `--json` output, in the same order.

## Testing

    just test                                    # every test, on one shared Postgres (needs cargo-nextest)
    cargo test                                   # the same, a Postgres container per test
    cargo test --test it writes::                # just the end-to-end write tests
    cargo test --test it restructure::           # just the end-to-end restructuring tests
    cargo test --test it tls::                   # just the TLS-to-Postgres tests
    OKF_PARITY_CATALOG=~/repos/pg_knowledge_catalog \
        cargo test --test it parity:: -- --ignored    # live parity against okf.py
    OKF_PARITY_CATALOG=~/repos/pg_knowledge_catalog \
        cargo test --test it roundtrip:: -- --ignored # the real catalog round-trips
    OKF_PARITY_CATALOG=~/repos/pg_knowledge_catalog \
        cargo test --release --test it smoke:: -- --ignored --nocapture   # timings
    UPDATE_GOLDEN=1 cargo test --test it -- --ignored --exact parity::regenerate_goldens
    just test-ui                                 # the web console's browser journeys
    just test-worker                             # the mobile reader's worker and page modules (Node)

The integration tests are one test binary, `tests/it.rs` (`--test it`), with
one module per former test file, so `writes::` selects `tests/writes.rs`. A
`cargo test` filter matches a substring of the test's path, so `parity::` also
selects the `admin_parity::` tests and `smoke::` the `ui_e2e::smoke::` ones;
the `--ignored` commands above are not affected, because those are not
`#[ignore]`. Four tests that set process-wide state (`telemetry_install`,
`telemetry_sdk_disabled`, `cimd_no_proxy`, `redis_acl_startup`) are binaries of their own:
`cargo test --test telemetry_install`. So is `snapshot_weight`, whose counting
`#[global_allocator]` would otherwise instrument every test in `it`:
`cargo test --release --test snapshot_weight -- --ignored --nocapture`.

The database tests need Docker. Each test gets a throwaway database of its
own, dropped when it is done, on the server `TEST_PG_URL` names (a
`postgres://user:password@host:port` URL with no database name). `just test`
and `just test-ui` run through `scripts/test-pg.sh run`, which starts one
`postgres:17-alpine` container for the whole run (data in RAM, no fsync,
sized for the CPU count or `TEST_PG_JOBS`) and removes it when the run ends,
even on failure. Each process migrates once per server, into a template
database named after a hash of the migrations, and copies it per test; a run
that was killed leaves databases behind, and the next run drops those over an
hour old. To keep one server across runs (the recipes then reuse it and start
or stop nothing):

    export TEST_PG_URL=$(scripts/test-pg.sh up okf-mcp-test-pg)
    scripts/test-pg.sh down okf-mcp-test-pg      # when done

The Redis tests (two-replica tests, rate limits, sessions) share servers the
same way: `just test` runs through `scripts/test-redis.sh run`, which starts
one `redis:7.4-alpine` and one one-node Valkey cluster for the whole run and
passes them as `TEST_REDIS_URL` and `TEST_REDIS_CLUSTER_URL`. Each test uses a
key prefix of its own, so tests never meet. A test that needs a server to
itself (it stops Redis, changes the `default` user, or kills every pub/sub
connection) calls `TestRedis::dedicated()` and still starts a container of its
own. To keep the servers across runs:

    eval "$(scripts/test-redis.sh up okf-mcp-test-redis)"
    export TEST_REDIS_URL TEST_REDIS_CLUSTER_URL
    scripts/test-redis.sh down okf-mcp-test-redis      # when done

Without the variables every Redis test starts its own container.

`just test` runs the suite twice, once for each store mode of the test
harness: `OKF_TEST_STORE=same` (the default; the catalog data lives in the
account database) and `OKF_TEST_STORE=separate` (the store `main` is a second
database, copied from its own template and registered as a `host` store).
`OKF_TEST_STORE=separate cargo test` runs one mode by hand.

Without `TEST_PG_URL` (a plain `cargo test`), every test starts its own
container (via `testcontainers`) and removes it when done, which is several
hundred containers per run. Without Docker the tests fail at once with "is
docker reachable?". `tests/tls.rs` always starts its own containers, since it
needs a server with TLS. The roundtrip, storage and server smoke
runs need Docker too, and the real-catalog round trip needs `git` (it imports
`git archive` of the checkout).

The live parity tests need `python3` (3.12 or later: sprawl's scores depend
on its float `sum()`) and `okf.py` (`OKF_PY`, default
`~/repos/pg_knowledge_catalog/tools/okf.py`). The real catalog is read in
place and never copied into this repository. `#[ignore]` marks a test that
plain `cargo test` skips; `-- --ignored` runs only those.

The browser journeys (`tests/ui_e2e`, run by `just test-ui` and by plain
`cargo test`) drive headless Chromium through `rustwright`. They need Docker
too, and find Chromium through `RUSTWRIGHT_CHROMIUM`, `CHROME`, `CHROMIUM`,
the Playwright cache or `PATH`; without one, each journey prints a skip line
and passes.

The reader's Node tests (`tests/read_worker`, run by `just test-worker` and
first in `just test`) load `src/http/read/sw.js` into a `node:vm` context
with an in-memory Cache Storage and a fetch the test answers, and test the
page modules in `src/http/read/js/` that need no DOM against the same fakes.
They run under Node's built-in test runner (Node 18.19+ or 20.6+, no npm
packages). Without `node` on `PATH`, or with an older one, the recipe prints
a skip line and passes.

Before a push, also run `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and
`RUSTDOCFLAGS="-D warnings" cargo doc --no-deps`.

## License

okf-mcp is licensed under the GNU Affero General Public License v3.0 only
(`AGPL-3.0-only`). See [LICENSE](LICENSE) for the full text.
