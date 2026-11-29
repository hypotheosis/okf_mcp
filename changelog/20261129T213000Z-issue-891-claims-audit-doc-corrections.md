# Issue #891: small doc corrections from the baseline claims audit

## Cause

The baseline claims audit (#889) refuted several statements in the docs. In
each case the code holds the intended behaviour: a later milestone changed the
design on purpose and a sentence was missed.

## Change

- `README.md`: unknown config keys (top level ignored; `[redis]`, `[feedback]`
  and `[[auth.oidc]]` refuse them), what the subcommands read from the config
  file, the `rediss://` wording for ElastiCache Serverless, the maintenance
  consent flags named, the tool-hint paragraph without counts, the `/healthz`
  key `cached_catalogs`, the `GET /signin` row split from the rest of sign-in,
  the import check order, and the changeset discard wording.
- `docs/operations.md`: the same unknown-key sentence, the image tags and
  triggers and their 30-day expiry, what start-up loads before the port opens,
  the passkey ceremony store with and without `[redis]`, the `[redis]` minimum
  version (0.21.0), and the Grafana histogram sentence without a count.
- `docs/maintenance-kubernetes.md`: "Publication prerequisite" now describes
  the published runner image.
- `AGENTS.md`: the gate row lists `worker` and says which gates take the
  shared lock.
- `src/cli.rs`: the start-up error context is `load the settings`.

The README tool-count text had already been updated for #1062 (21 read tools,
47 tools in all), so the counts were dropped there rather than corrected.
The `[redis]` YAML example uses a `<0.21.0 or later>` placeholder, not the
example version, because `scripts/release.py` expects exactly four pinned
version mentions in `docs/operations.md`.
