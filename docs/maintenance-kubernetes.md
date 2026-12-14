# Maintenance runner image

## Publication

Each `v*` release publishes `ghcr.io/hypotheosis/okf-maintenance:<version>` for
`linux/amd64` only (`.github/workflows/maintenance-image.yml`; the tags on GHCR
start at 0.13.0). Every push to `main` and every manual dispatch publishes only
`sha-<full commit SHA>`, even when dispatched from a tag ref, and
`image-cleanup.yml` deletes images that carry only a `sha-` tag after 30 days.
Neither produces `latest`. Manual OCI version labels identify the commit, not
a release. The server image and its workflow are separate (`docs/operations.md`,
"The image"). Before deployment, verify and pin the runner's immutable digest; a
version tag is not immutable. Validate mirror availability separately. No image
publication or deployment is performed by local checks.

## Runtime contract for Argo

| Setting | Value |
| --- | --- |
| Runner | `/usr/local/bin/okf-maintenance` |
| Claude | `/usr/local/bin/claude-2.1.319` |
| Claude expected version output | `2.1.319 (Claude Code)` |
| Entrypoint | `/usr/local/bin/maintenance-entrypoint` |
| Default arguments | `--help` (no inference) |
| Runtime UID:GID | `10001:10001` |
| Executable ownership/mode | root:root, `0755` |
| Entrypoint umask | `077`; `exec` preserves arguments, exit status and signals |
| Architecture | `linux/amd64`; schedule only on amd64 nodes |
| Writable temporary storage | mount bounded writable `/tmp`; `HOME`/`TMPDIR` are `/tmp` |
| Persistent state | separately mount trusted ancestor `/var/lib/okf-maintenance`; private journal child `/var/lib/okf-maintenance/journal` |
| Proposed config path | `/etc/okf-maintenance/config.toml` (read-only mount) |

Read-only root, dropped capabilities and no privilege escalation work for the
executables' offline version/help probes with a writable `/tmp`. Journal storage
must be persistent, not `/tmp`: Task 2 must bootstrap/validate the UID-10001,
mode-0700 child without weakening trusted-ancestor checks or using `fsGroup`.
No journal is created or repaired by the image entrypoint. Runtime CA certificates,
C/C++ runtime libraries and libatomic are installed; no runtime downloader or
installer is needed. Executables use fixed absolute paths.

Native Claude is downloaded from
`https://downloads.claude.ai/claude-code-releases/2.1.319/linux-x64/claude`.
Its SHA-256 is
`dabafec82ca1319fa43d8be36a10fc61b1d11821cb98ad5df04ad95e199b8eed`,
from the [official version manifest](https://downloads.claude.ai/claude-code-releases/2.1.319/manifest.json).
The build verifies bytes before making the artifact executable, then checks exact
version and help without network access. It never executes a latest installer.
Rust uses the existing `1.99.1` toolchain convention and `cargo build --locked`;
only manifests, production `src` (including the runtime MCP contract) and
migrations enter the Rust build stage. Tests/fixtures are not build inputs.

Credentials are supplied **only at runtime through environment references** named
`OKF_MAINTENANCE_TOKEN` and `ANTHROPIC_API_KEY`; neither values nor credentials are
baked into this image. The MCP token must be restricted to Read +
`maintenance_report` on `pg`, without canonical Write/database access.
`ANTHROPIC_API_KEY` belongs to the `claude_cli` provider; `run-loop` reads
`OKF_MAINTENANCE_PROVIDER_KEY` instead (see the next section).

## Running `run-loop` as a Deployment

`run-loop` investigates every catalog its key reaches, round-robin, until it
receives SIGTERM. It needs a flat-rate provider (`openai_compatible_flatrate`) and
refuses `claude_cli`; the image still ships the pinned Claude CLI, unchanged. The
behaviour, state layout and failure handling are in
[operations.md](operations.md#the-run-loop-command); the provider keys are in
[Provider kinds and secrets](operations.md#provider-kinds-and-secrets). This
repository ships no manifests. For the operator's deployment:

| Setting | Value |
| --- | --- |
| Workload | one `Deployment`, `replicas: 1`, `strategy: Recreate`, in place of the CronJob |
| Arguments | `run-loop --config /etc/okf-maintenance/config.toml` |
| Config | [config-flatrate.toml](../examples/maintenance/config-flatrate.toml), read-only mount; no `catalog` key |
| Secrets (environment references) | `OKF_MAINTENANCE_TOKEN` and `OKF_MAINTENANCE_PROVIDER_KEY` |
| Token | Read + `maintenance_report` that reaches all catalogs; no Write |
| State | a persistent volume as above; `state_dir` is the loop's own directory, for example `/var/lib/okf-maintenance/loop` (created 0700 under the trusted ancestor), not a `run-once` journal directory |
| Restarts | allowed: a repeated flat-rate call costs nothing extra and the journal prevents a repeated submission |
| `terminationGracePeriodSeconds` | at least `request_timeout_seconds` + 60 |
| Probes | none: the runner serves no HTTP; it logs one line per turn and one per lap to stderr, and one startup check line |
| Pod security | unchanged from the contract above |

`Recreate` stops the old pod before the new one starts, so two loops never share the
volume; the state lock refuses a second one anyway. `OKF_MAINTENANCE_TOKEN` is rotated with a
restart: stop the loop, check that no journal is unfinished (the `jq` check in
operations.md; the log does not prove it), switch the token and start it with the same
`state_dir`. Finished journals re-bind to the new token on each catalog's next turn.
A journal still unfinished at the switch refuses the new token and its catalog is set
aside, so put the old token back to resolve it. A changed endpoint, origin or catalog is
never a rotation (key rotation in operations.md). Rotating
`OKF_MAINTENANCE_PROVIDER_KEY` is a plain restart.

Privacy: catalogs are in maintenance unless their owners turn it off, the runner reads
them without an unlock, and their text is sent to the configured provider under the
operator's terms. Before deploying, run the live check in
[operations.md](operations.md#privacy-and-a-live-check-before-deploying-run-loop):
one `run-once` for one catalog with `batch_size = 1`, then review the report and the
journal.

## Local verification (no provider calls)

Requires Python 3 with PyYAML, ShellCheck and Docker/BuildKit:

```sh
python3 -B -m unittest discover -s scripts -p 'test_maintenance_image.py' -v
shellcheck scripts/maintenance-entrypoint.sh
```

Build `Dockerfile.maintenance` as a local image with `--platform linux/amd64`.
For a private workspace, first copy only existing paths from
`git ls-files --cached --others --exclude-standard -z` into an isolated context,
skipping deleted paths and preserving symlinks. This includes untracked new
packaging files without sending ignored private `.superpowers/` artifacts.
Do not use the dirty release checkout or `git archive HEAD` (which omits new files).
Then run the full packaging/container suite against that local image:

```sh
MAINTENANCE_TEST_IMAGE=okf-maintenance:task1-local \
  python3 -B -m unittest discover -s scripts -p 'test_maintenance_image.py' -v
```

Container tests use `--network=none`, `--read-only`, dropped capabilities and a
bounded writable `/tmp`, with no credential injection. They exercise version,
help, executable digest/ownership and private file modes, not provider inference.
These checks do not validate a paid invocation, persistent-volume bootstrap,
cluster admission/storage behavior, present-day facts or report quality.

## Activation remains a separate decision

Task 2 must keep scheduling suspended and both model-upload/budget consents false.
Before enabling: publish/verify the future image, provision dedicated credentials,
review the unverified proposed model `claude-sonnet-4-6` and account quotas,
validate persistent storage/admission, and complete human corpus review plus a
separately authorized one-item sanitized live smoke. Preflight is not inference
validation. Creating a manual Job bypasses CronJob suspension and also requires
explicit authorization. No paid provider call is part of image verification.
