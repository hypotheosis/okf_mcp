# Maintenance runner: provider kinds and a continuous loop

Status: design approved 2026-11-30; not yet planned or implemented.

## Intent

Let the report-only maintenance runner use a flat-rate, OpenAI-compatible
inference provider that allows one call at a time, and run continuously
through every catalog on the server instead of once a day for one catalog.
Keep the existing Claude Code CLI path, with its metered USD budgets, for
operators who want it. Leave room for a future metered OpenAI-compatible
provider.

The motivating provider is a flat-rate OpenAI-compatible gateway serving a
reasoning model. A probe on 2026-11-30 against it showed:

- `chat/completions` with Bearer authentication.
- `response_format: {type: "json_schema", strict: true}` is enforced: a
  prompt that asked for an extra field, a value outside an enum and more
  array items than `maxItems` produced output matching the schema.
  `json_object` and a plain call followed the prompt and broke the schema.
- Reasoning tokens count against `max_tokens`; a 400-token limit ended with
  `finish_reason: "length"` and no content.
- No rate-limit headers (`x-ratelimit-*`, `Retry-After`) on success.
- Usage reports `prompt_tokens`, `completion_tokens`,
  `prompt_tokens_details.cached_tokens` and a nonstandard
  `created_cache_tokens`.

## Background (current runner)

- `okf-maintenance run-once` runs one bounded batch for one catalog: it
  claims up to `batch_size` leases, investigates them one at a time
  (renewing leases every 60 seconds) and submits reports. Each run creates
  one server `maintenance_runs` row.
- Inference goes through the `Inference` trait. The only implementation,
  `ClaudeAdapter`, runs a pinned Claude Code binary with `--bare`, a cleared
  environment and only `ANTHROPIC_API_KEY`, behind a process-wide lock, so
  there is already never more than one call in flight.
- The model gets no tools. The collector gathers evidence over MCP; the
  model returns one JSON proposal checked against `proposal_schema()`, then
  `decode_proposal` and `to_submission`.
- Budgets are USD reservations per call and per run, `max_invocations`, an
  observed token stop and two consent flags.
- `JournalStore::open(state_dir, binding)` locks one journal bound to one
  `Binding` (origin, endpoint, catalog, credential hash).
- Deployment is a suspended daily CronJob with `backoffLimit: 0` and no
  restarts, because a repeated paid call could bill twice.
- Catalogs are in maintenance by default (`catalogs.maintenance` defaults to
  `true`); an owner may turn it off. A key with `maintenance_report` and Read
  is admitted as `Admission::Maintenance` without an unlock, and refused
  only with `MaintenanceOff`.

## Decisions

1. **Provider kinds.** `claude_cli` (metered, existing) and
   `openai_compatible_flatrate` (new). A future `openai_compatible_metered`
   reuses the new adapter with the metered billing policy. No provider is
   removed.
2. **Billing is a property of the provider kind**, not a separate setting.
3. **Operator-wide scope.** The loop goes through every catalog the
   maintenance key reaches; with an `all_catalogs` key, that is the whole
   server.
4. **Consent stays opt-out.** Every catalog is in unless its owner turned
   maintenance off. The operator's terms of service are the consent for
   sending catalog text to the configured provider. The documentation must
   say plainly that the runner reads catalogs without an unlock and sends
   their text to a third party.
5. **Approach: a loop around `run_once`.** Not a streaming supervisor (it
   would rework the journal state machine and run lifecycle) and not a
   frequent CronJob (gaps and pod start per run).

## Non-goals

- Implementing `openai_compatible_metered` or a daily spending cap.
- Running `run-loop` with a metered provider.
- Changing the server's maintenance tools, candidate selection, review
  interval or the opt-out default.
- Prompt caching, a system prompt split or tool calling.
- Metrics export from the runner; it logs fixed reason codes only.
- Migrating, merging or deleting existing journals automatically.

## Section 1: provider and billing seam

### Configuration

Provider settings move into a `[provider]` table selected by `kind`. Shared
keys stay at the top level.

```toml
endpoint   = "https://catalog.example.com/mcp"
state_dir  = "/var/lib/okf-maintenance"
model      = "provider-model-id"
allow_model_upload = true        # required for every provider
batch_size = 10
max_run_seconds = 1740           # per run, that is per catalog turn
catalog    = "example"           # run-once and preflight only

[provider]
kind = "openai_compatible_flatrate"
base_url = "https://gateway.example.com/v1"   # HTTPS only
max_output_tokens = 16000        # reasoning tokens count against this
request_timeout_seconds = 300

[loop]                           # run-loop only
idle_min_seconds = 60
idle_max_seconds = 3600
```

For `kind = "claude_cli"` the table holds `claude_binary`,
`expected_claude_version`, `invocation_microusd`, `run_microusd`,
`observed_token_stop`, `acknowledge_inflight_budget_overshoot` and
`require_hard_billing_cap`, with today's meaning and validation.

A config with no `[provider]` table and today's flat keys loads as
`claude_cli`, unchanged. Mixing flat Claude keys with a `[provider]` table
is refused. Unknown keys and unknown kinds are refused (`deny_unknown_fields`
stays). `base_url` must be `https://`; a loopback `http://` URL is accepted
only in tests. `max_output_tokens` and `request_timeout_seconds` must be
positive. `catalog` is required by `run-once` and `preflight` and refused by
`run-loop`, which discovers catalogs. `[loop]` is refused by `run-once`.
`max_invocations` keeps its existing meaning for both kinds.

### Secrets

Each kind reads exactly one provider variable, plus `OKF_MAINTENANCE_TOKEN`:

| Kind | Variable |
|---|---|
| `claude_cli` | `ANTHROPIC_API_KEY` |
| `openai_compatible_flatrate` | `OKF_MAINTENANCE_PROVIDER_KEY` |

`Secrets::from_env` takes the kind and reads only its variable. A kind never
reads or passes on another kind's key. Values are never accepted from TOML
or flags.

### Billing policy

The supervisor's `budget()` and `observed_budget()` checks delegate to a
policy chosen by the provider kind:

- **Metered** (`claude_cli`): today's checks, unchanged, including
  `accounting_known`, reservations, the observed token stop and per-call
  cost.
- **Flat rate** (`openai_compatible_flatrate`): no USD or token checks.
  `max_invocations` and the run deadline still apply. Token usage is still
  recorded in the journal and the run summary, for reporting only.
  `accounting_known` is not required.

  > **Clarified (issue #1328, 2026-12-14).** Merged #1657 (PR #1661) makes a
  > settled provider failure, a lost call task, an overdue call and a
  > crash-interrupted invocation per-item failures (`child` for the last
  > three) that never stop a flat-rate run. Two stops remain: process
  > cancellation during a call (the owner asked to stop, and the call's fate
  > is unknown) and `provider_busy`. A metered run still ends with
  > `unknown_accounting` for an unknown call outcome.

`ModelRequest.budget_usd` becomes `Option<String>`, set only by the metered
policy. Consent: `allow_model_upload` is required for both kinds;
`acknowledge_inflight_budget_overshoot` applies to metered kinds only.

### OpenAI-compatible adapter

A new `Inference` implementation, `OpenAiCompatibleAdapter`, using the
existing `reqwest` dependency (no SDK):

- One `POST {base_url}/chat/completions` per item, with
  `Authorization: Bearer <key>`, body:
  `{model, max_tokens: max_output_tokens, messages: [{role: "user",
  content: <prompt>}], response_format: {type: "json_schema", json_schema:
  {name: "proposal", strict: true, schema: proposal_schema()}}}`.
- Redirects are not followed. The response body is read up to a fixed cap
  (the same order as the CLI adapter's stdout cap); one byte over is
  `provider_reply`.
- Success requires HTTP 200, valid JSON, `choices[0].finish_reason ==
  "stop"` and a string `choices[0].message.content`, which goes to the
  existing `decode_proposal`.
- Usage maps to the supervisor's additive convention (input + output +
  cache_creation + cache_read is the item's total). OpenAI's `prompt_tokens`
  already includes the cached subsets, so `input` is `prompt_tokens` minus
  `prompt_tokens_details.created_cache_tokens` (when present) and
  `prompt_tokens_details.cached_tokens`, saturating at zero;
  `completion_tokens` is `output`, `cached_tokens` is `cache_read` and
  `created_cache_tokens` is `cache_creation`; `cost_microusd` is 0. Missing
  usage or details are recorded as zero, not as an error, under the flat-rate
  policy.
- `429` and `5xx` are retried: 3 attempts in all, waiting `Retry-After`
  seconds when present (capped at 60) and otherwise 2, then 4 seconds. The
  wait honours cancellation and the request timeout covers each attempt.
- The adapter keeps the existing process-wide inference lock.
- Response bodies, prompts and the key are never logged or put into an
  error.

Preflight for this kind checks configuration and the HTTPS URL only. It does
not call the provider.

## Section 2: the loop

### Command

`okf-maintenance run-loop --config <path>` runs until SIGTERM or SIGINT. It
refuses a metered provider kind with a configuration error that says
`run-loop` needs a flat-rate provider. `run-once` and `preflight` keep their
behaviour and accept either kind.

Startup checks the config, takes the loop lock (Section 3), connects the MCP
client and checks the credential once. For `claude_cli` (reachable only
through `run-once` and `preflight`), the existing CLI preflight is
unchanged.

### One lap

1. Call `list_catalogs` with the maintenance key; sort by catalog id.
   Fetched fresh every lap.
2. Start at the first catalog after the one recorded in the `cursor` file
   (Section 3), wrapping around.
3. For each catalog, run one turn: `run_once_with_deadline` with a copy of
   the config whose `catalog` is set, a fresh MCP connection for that turn,
   the provider's `Inference`, and that catalog's journal store. The turn is bounded by
   `batch_size`, `max_invocations` and `max_run_seconds`. After the turn,
   write the cursor.

   > **Changed (issue #1328, pgrace decision 2026-12-14).** The loop opens
   > one MCP connection per turn, because a catalog's refusal poisons its
   > client. The provider's `Inference` adapter is the only object shared
   > across turns.
4. A turn ending in `MaintenanceOff`, `Suspended` or a claim with no leases
   moves on. Nothing is claimed and no run row is created.

### Idle backoff

When a full lap does no work in any catalog (no leases claimed and no
journal recovered), the loop sleeps. The first idle sleep is
`idle_min_seconds`; each further idle lap doubles it up to
`idle_max_seconds`. Any lap with work resets it to the minimum. Sleeps honour
cancellation.

A turn counts as work only when it ends `completed` or `budget` and the
catalog's journal is no longer unfinished afterwards. The summary's reason is
the run's first stop cause and survives a failed close, so a recovery that
cannot finish the run can keep reporting `budget`; such a turn is a failure
(backoff, and set aside after three in a row), not work.

### One call at a time

Turns run sequentially and the adapter holds the process-wide lock, so at
most one inference is in flight regardless of what the provider allows.

### Failures

| Failure | Scope | Response |
|---|---|---|
| An item fails (`invalid_proposal`, `truncated`, `provider_reply`, `provider_http`) | Item | Existing per-item failure handling; the turn continues |
| A turn ends with an operational interruption (exit-code-4 summary) | Catalog | Log the fixed reason; next catalog |
| `provider_busy`, or the MCP credential refused | Global | End the lap; apply the idle backoff |
| A turn ends with reason `config` or `contract` (returned as an error or inside the summary) | Process | Stop the loop with a configuration error: the config or the server contract is wrong, so other catalogs cannot help |
| `run_once` returns `Err` (journal persistence or integrity) | Catalog | Set the catalog aside for the rest of the process; log it once per lap; never touch its journal |

### Shutdown

A signal cancels the current turn. The loop waits for the in-flight call to
be reaped and recorded in the journal, writes the cursor, and exits 0. A
signal during catalog discovery or an idle sleep exits at once: neither
touches a journal. The
Deployment's `terminationGracePeriodSeconds` must be at least
`request_timeout_seconds` plus 60.

## Section 3: journals, recovery and deployment

### Layout

`run-loop` uses:

```
state_dir/
  lock                            # one loop per state_dir; the lock run-once takes,
                                  # so run-loop and run-once never share a state_dir
  cursor                          # last catalog id served
  catalogs/<sha256(catalog id)>/  # one JournalStore each
```

Each per-catalog directory is opened with the existing
`JournalStore::open`, with its own lock and `Binding`, and the same
ownership and mode checks as today. Hashing the id keeps catalog names out
of paths. The per-catalog lock refuses a second process on the same catalog.

`run-once` keeps today's layout: `lock` and `journal.json` directly in its
`state_dir`.

> **Changed (issue #1328, pgrace decision 2026-12-14).** The earlier text
> said `state_dir/journal`. There is no `journal` child directory in the code.
> The legacy journal `run-loop` checks is `state_dir/journal.json`.

If `run-loop` finds a
legacy journal there with unresolved state, it refuses to start and says to
finish it with `run-once`. It never moves, merges or deletes a journal.

### Recovery

- `run_once` already recovers an unfinished journal before it claims new
  work, so an interrupted turn finishes on that catalog's next turn.
- At startup, catalogs whose journals hold unresolved state are visited
  first, then normal laps begin. Unresolved means not terminal and either
  holding a run id or a pending mutation (a claim whose response was lost
  has no run id yet).
- A catalog the current listing shows suspended or with its store
  unavailable is skipped for that lap even with an unfinished journal, so
  refused recoveries never set it aside; its journal goes first on the
  first lap that lists it active again.
- An orphaned journal (its catalog no longer in `list_catalogs`: deleted, or
  reach lost) is still offered recovery each lap. If the server refuses, the
  catalog is set aside and logged for the operator.
- Rotating the maintenance key changes the binding's credential hash, so
  catalogs with unfinished journals refuse. Resolve them with the old key
  first, the same transition today's documentation describes.

### Deployment

Documented in the maintenance and Kubernetes docs; the manifests belong to
the operator's deployment repository.

- A Deployment with `replicas: 1` and `strategy: Recreate` replaces the
  CronJob for `run-loop`. Pod security, the persistent volume and the
  journal bootstrap are unchanged.
- Arguments: `run-loop --config /etc/okf-maintenance/config.toml`.
- Secrets: `OKF_MAINTENANCE_TOKEN` and the provider kind's variable.
- Token: Read + `maintenance_report` + `all_catalogs`; no Write.
- Restarts are allowed. A repeated flat-rate call costs nothing, and the
  journal already prevents a repeated submission. (Metered kinds cannot run
  `run-loop`.)
- `terminationGracePeriodSeconds` at least `request_timeout_seconds` + 60.
- No probes; the runner serves no HTTP. Each turn and each lap logs one
  line with fixed reason codes.
- The image is unchanged and still ships the pinned Claude CLI.

## Section 4: errors and testing

### Reason codes

| Code | Cause |
|---|---|
| `provider_http` | Non-2xx other than 429/5xx, connection or TLS failure, or a redirect |
| `provider_busy` | `429` or `5xx` after the retries |
| `truncated` | `finish_reason` other than `stop` |
| `provider_reply` | Body over the cap, not JSON, or no `choices[0].message.content` |
| `invalid_proposal` | Existing: fails `decode_proposal` or `to_submission` |

No code carries provider text.

### Tests

No test calls a real provider.

- **Adapter**, against a local fake HTTP server: exact request body (strict
  `json_schema` with `proposal_schema()`, model, `max_tokens`) and Bearer
  header; each reason code; redirect not followed; body cap at one byte
  over; `Retry-After` honoured and capped; 429 then 200 succeeds;
  cancellation mid-request and mid-wait; usage mapping including missing
  fields; no log line contains a body, prompt or key.
- **Config**: both kinds load; legacy flat keys load as `claude_cli`; mixed
  forms, unknown kind, non-HTTPS `base_url`, zero limits, `catalog` with
  `run-loop`, `[loop]` with `run-once`, and a missing or wrong-kind secret
  are refused; `run-loop` refuses a metered kind.
- **Billing**: the flat-rate policy ignores USD and token totals and
  unknown call outcomes (except process cancellation), and still stops at `max_invocations` and the
  deadline; every existing metered supervisor test passes unchanged.
- **Loop**, with a fake `CatalogClient`, fake `Inference` and injected
  clock and sleeper: round-robin order and cursor across a restart; skips
  for `MaintenanceOff`, `Suspended` and no leases; backoff doubling, cap and
  reset; a journal `Err` sets only that catalog aside; a global failure ends
  the lap; unfinished journals first; orphaned journal retried then set
  aside; legacy journal refusal; signal finishes the in-flight turn; the
  fake inference never sees two calls at once.

### Live check (operator, after merge)

One `run-once` for a single catalog with `batch_size = 1` against the
flat-rate provider, then a review of the report and journal, before
deploying `run-loop`. This is not part of the implementation.

### Documentation

- Maintenance and Kubernetes docs: provider kinds, secrets, `run-loop`,
  journal layout, the Deployment, and the privacy note (catalogs are in by
  default, the runner needs no unlock, and catalog text goes to the
  configured provider under the operator's terms).
- A second example config, `examples/maintenance/config-flatrate.toml`.
- A changelog entry under `changelog/`.
