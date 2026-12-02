# M23 Task 6: buckets registry, placement and admin surface (issue #1374)

## Added
- `src/store/buckets.rs`: the `buckets` table (read, add, replace, remove), `set_store_bucket`, the start-up `seed_default` and `missing_for_catalogs`. Each change records its audit entry (`bucket.added`, `bucket.changed`, `bucket.removed`, `store.bucket_changed`) in the transaction that makes it; a change to a bucket row (add, change, remove) also sends `Invalidation::Bucket` there. `store.bucket_changed` sends none: placement reads `stores.bucket` from the database, not a cache.
- `Buckets` in `src/attachments/buckets.rs`: moka caches of rows and clients, one build per bucket at a time; `AttachmentsUnavailable` when a client cannot be built; `probe` for the reachability check; `forget` and `forget_all`. `App::buckets()`.
- `Invalidation::Bucket { name }`, sent by every bucket-row change; each replica forgets that bucket's row and client, and every bucket on reconnect.
- `placement::bucket_for`; `catalogs::create` writes `catalogs.bucket` in the transaction that records the store; `CatalogRow.bucket`.
- `GET` and `POST /api/v1/buckets`, `GET`, `PUT` and `DELETE /api/v1/buckets/{name}`, `PUT /api/v1/stores/{store}/bucket`, for an admin key that reaches every catalog (none in `PROVISIONER_ROUTES`).
- `okf-mcp buckets list|show|add|set|remove` and `okf-mcp stores set-bucket <store> <bucket|--none>`.
- Tests: the twelve the plan lists, plus unreachable, bad-reference, unknown-store, unchanged-row, seeding and invalidation tests, and a command-line test set.

## Changed
- With attachments enabled, `App::load` makes the `default` row equal `[attachments.default_bucket]` and refuses to start while a catalog names a bucket with no row. With them disabled nothing is read.
- `BucketRow::validate` refuses an endpoint or public endpoint that carries a user name or password.

## Notes
- A referenced bucket's `backend`, `bucket`, `prefix` and `root` cannot change (P7), by the API, the command line or the configuration; `endpoint`, `public_endpoint`, `region`, `force_path_style`, `download` and `credential` can.
- `default` belongs to the configuration: it cannot be added, replaced or removed through the admin surface.
- The reachability check is a `HEAD` on a random key. S3 answers a missing bucket and a missing key alike, so it proves the endpoint and credential work, not that the bucket exists. Its refusal names no host, directory or credential, and an audit entry lists changed field names only.
- Admin-supplied `endpoint` and `root` are server-side request and file-system surfaces; the checks (absolute root with no `..`, no user info in a URL) are the only ones, so the admin credential is trusted with where a bucket points.
- The plan's Task 6 section carries a dated correction note (issue #1374). The documentation of the routes and the parity table is Task 17's.
- `PUT /buckets/{name}` checks, without locks, that something changed and that a location change is allowed, then probes, then checks again under the row lock; an unchanged `PUT` never probes and a refused one never touches the new location. An unknown body key gets 409 on both `POST` and `PUT`.
- `okf-mcp buckets add` and `set` run the reachability check in the command's own environment (network, credentials, directories). Run them where the server runs, for example inside its container: a bucket reachable from the operator's host may not be from the server, and the reverse.
