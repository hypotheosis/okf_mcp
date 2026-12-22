#!/usr/bin/env bash
# gate.sh <gate> [extra args...]
#
# Runs one project gate under the cross-worktree lock and a hard timeout.
# Several agents share one machine, so heavy gates must not run at once, and a
# hung test must never stall a task: a timeout exit (124) means "a test hung",
# never "pass" or an ordinary failure.
#
# Gates and their limits (override a limit with AGENTIC_TIMEOUT_<GATE>, e.g.
# AGENTIC_TIMEOUT_TEST=90m):
#   fmt      just fmt                     5m   (no lock)
#   lint     just lint                    30m
#   test     just test                    75m  (nextest and doctests twice: OKF_TEST_STORE=same, then =separate)
#            Before it, when the change touches a release_paths file (below), it runs the
#            release suite (just test-release, no lock, #1135); a failure there fails the gate.
#            Likewise, when the change touches tools/agentic (agentic_paths, below), it runs
#            the agentic suite first (just test-agentic, no lock, #1221).
#   test-ui  just test-ui                 60m
#   narrow   cargo test <args...>         15m  (no lock; for iterating)
#   dylint   just dylint                  45m  (the first run builds the lint library)
#   worker   just test-worker             5m   (no lock; the reader's Node tests, also run by test)
#   release  just test-release            5m   (no lock; scripts/test_release.py, the release tooling's tests)
#   agentic  just test-agentic [filter...] 5m  (no lock; tools/agentic/tests/run.sh, this tooling's own tests; about 63 s)
#   build-release  cargo build --release --locked --bin okf-mcp  40m  (the image's build step; a release-only compile failure, #1227)
#   mcpjam   just test-mcpjam             20m  (the MCPJam scenarios against a local server, tests/mcpjam/)
#
# Docs-only and tooling-only changes: every gate but release and agentic exits 0
# without running when the change against origin/main is only prose or claims.json
# (`skipped: "docs-only"`), or only those plus tools/agentic and .github
# (`skipped: "tooling-only"`; test still runs the agentic and release suites
# first). See "Docs-only changes" below; AGENTIC_DOCS_SKIP=0 turns it off.
#
# Before a gate that builds, an installed seeding command (AGENTIC_SEED_CMD,
# default cargo-warm) may fill an empty cargo build dir; see below.
#
# The limit counts time spent waiting for the lock (flock -w), so a gate stuck
# behind a hung holder also fails instead of waiting forever.
#
# The gate runs in its own session (setsid, via lib.sh's agentic_run_bounded),
# so its whole process group can be stopped. On timeout the group gets TERM,
# then KILL after a grace period (AGENTIC_GATE_KILL_AFTER, default 60 s). On
# every other exit too (pass, failure, a killed gate, or INT/TERM to gate.sh),
# whatever is left of the group is stopped the same way. gate.sh returns only once the group is empty,
# so nothing it started (a test that ignores TERM, a stray background job)
# outlives it. gate.sh holds the lock until then, and the gate's children
# never inherit it, so a daemon that leaves the group (setsid) cannot keep it.
# One exception to "the group is empty" (#948): a process that survives KILL (an
# uninterruptible kernel wait) is abandoned 5 s after KILL,
# with a warning on stderr, so it can't hang gate.sh; the lock is
# still freed.
#
# Timing (#1190): on every exit after the gate was chosen, one summary line goes
# to stderr, after the gate's own output (and after the HANG hint):
#   gate.sh: <gate> waited <N> s for the lock, seed <N> s, ran <N> s (exit <code>)
# "waited" only for gates that take the lock; "seed" only when the seeding
# command ran; "ran" only when the gate started (a lock timeout never starts it,
# and its "waited" is the whole limit). Whole seconds, from $SECONDS.
#
# Result record (#1397): on every exit after the gate was chosen (a usage error
# excepted), gate-record.sh appends one JSON line to
# <worktree>/target/gate-records/<first 12 of HEAD>.jsonl (AGENTIC_RECORD_DIR
# replaces the directory) with the head SHA and a dirty flag as they were before
# the gate started, whether HEAD or the tree changed while it ran
# (changed_during_run: such a record validates no head), the gate and its
# arguments, the exit code, the start and end time, the environment that steers
# tests (NEXTEST_TEST_THREADS, OKF_TEST_STORE) and the toolchain versions. For
# test, test-ui, narrow, agentic, mcpjam and worker the gate's output (stdout and stderr, merged) is also
# kept in <head>-<gate>-<random>.log beside it, and the record carries the counts
# per pass (run, passed, failed, skipped, flaky with the flaky test names), so a
# PR's Validation section can cite the file. The summary line goes to stderr
# after the timing line:
#   gate.sh: record: <gate> head <sha12> [(changed during run)] exit <code>, <mode> <n> run ... -> <file>
# No record for a usage error or when gate.sh itself dies of INT or TERM. A record
# that cannot be written only warns; it never changes the gate's exit
# status. See gate-record.sh, and gate-check.sh for recorded revert/mutation
# checks and repeat runs.
#
# Start lines (#1331): just before the gate starts, so the gate's output names what it ran on:
#   gate.sh: start: <gate> head <full sha>, clean tree
#   gate.sh: start: <gate> head <full sha>, dirty tree (fingerprint <12 hex>), <n> changed file(s):
#   gate.sh: start:   <XY> <path>        (git status --short names, first 20, then "... and <n> more")
# They go to stderr and, for the gates whose output is saved (above), are also the first lines
# of the log file. They come before the release and agentic suites that `test` runs first, so a
# failing suite's output and log name the head too. Not printed for a skipped gate or when
# AGENTIC_RECORD=0. Names only, never diff contents.
#
# Exit codes:
#   the gate's own, when it exits by itself; if it left processes behind they
#     are stopped and a warning on stderr says so;
#   124 on timeout, or when the gate was killed (137), with a hint on stderr;
#   130 or 143 when gate.sh itself gets INT or TERM (it stops the gate, then
#     dies of the same signal).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

# `gate.sh --known <gate>` runs nothing: it exits 0 for a gate this script knows and 2 for any
# other (gate-check.sh checks a name before it changes the tree for it, #1523).
known_only=0
if [ "${1:-}" = --known ]; then
    known_only=1
    shift
fi
gate=${1:?usage: gate.sh fmt|lint|test|test-ui|dylint|worker|release|agentic|build-release|mcpjam|narrow [args...]}
shift
record_args=("$@")

# Build against the committed sqlx query data, as the justfile does, so a
# DATABASE_URL in the caller's environment never steers a gate (the narrow
# gate runs cargo directly and would otherwise miss the justfile's setting).
# A value the caller set explicitly is kept.
export SQLX_OFFLINE="${SQLX_OFFLINE-true}"

lock="$(agentic_state_dir)/gates.lock"
kill_after=${AGENTIC_GATE_KILL_AFTER:-60}

case "$gate" in
    fmt)     limit=${AGENTIC_TIMEOUT_FMT:-5m};     locked=0; cmd=(just fmt "$@") ;;
    lint)    limit=${AGENTIC_TIMEOUT_LINT:-30m};   locked=1; cmd=(just lint "$@") ;;
    test)    limit=${AGENTIC_TIMEOUT_TEST:-75m};   locked=1; cmd=(just test "$@") ;;
    test-ui) limit=${AGENTIC_TIMEOUT_TEST_UI:-60m}; locked=1; cmd=(just test-ui "$@") ;;
    dylint)  limit=${AGENTIC_TIMEOUT_DYLINT:-45m};  locked=1; cmd=(just dylint "$@") ;;
    worker)  limit=${AGENTIC_TIMEOUT_WORKER:-5m};  locked=0; cmd=(just test-worker "$@") ;;
    release) limit=${AGENTIC_TIMEOUT_RELEASE:-5m}; locked=0; cmd=(just test-release "$@") ;;
    # No lock: the suite builds nothing and starts no container; it works in
    # throwaway directories with stub gh/just/cargo, so it can run beside another
    # worktree's heavy gate. 63 s at 4 jobs (75 s measured through this gate); 5m is about 4 times that.
    agentic) limit=${AGENTIC_TIMEOUT_AGENTIC:-5m}; locked=0; cmd=(just test-agentic "$@") ;;
    # The Dockerfile's own build step, so a failure only the release profile
    # shows (rustc's query depth limit on a deep future, #1227) is caught
    # before merge. Heavy, hence the lock; it builds into the shared target dir.
    # It builds with the rustc the Dockerfile pins (a newer rustc did not show
    # #1227), so the toolchain must be installed (`rustup toolchain install`).
    build-release) limit=${AGENTIC_TIMEOUT_BUILD_RELEASE:-40m}; locked=1
             image_rust=$(sed -n 's/^FROM \([^ ]*\/\)\{0,1\}rust:\([0-9][0-9.]*\)-.* AS chef$/\2/p' "$here/../../Dockerfile")
             [ -n "$image_rust" ] || { echo "gate.sh: no 'FROM [<registry>/...]rust:<version>-... AS chef' in the Dockerfile" >&2; exit 2; }
             export AGENTIC_RECORD_TOOLCHAIN=$image_rust
             cmd=(cargo "+$image_rust" build --release --locked --bin okf-mcp "$@") ;;
    # Always the local server built from this checkout, on a throwaway
    # Postgres: a remote target (OKF_MCP_URL) would test what is deployed,
    # not this change; OKF_MCP_BIN would test another build; and the suite
    # prefers DATABASE_URL over the test server's TEST_PG_URL, so a real
    # database must never reach it.
    mcpjam)  limit=${AGENTIC_TIMEOUT_MCPJAM:-20m}; locked=1
             cmd=(env -u OKF_MCP_URL -u OKF_MCP_KEY -u OKF_MCP_API_URL -u OKF_MCP_ISOLATION
                  -u OKF_MCP_CATALOG -u OKF_MCP_BIN -u DATABASE_URL just test-mcpjam "$@") ;;
    narrow)  limit=${AGENTIC_TIMEOUT_NARROW:-15m}; locked=0; cmd=(cargo test "$@") ;;
    *) echo "gate.sh: unknown gate '$gate'" >&2; exit 2 ;;
esac
[ "$known_only" = 0 ] || exit 0

# The result record (#1397). `record_gate <exit code>` writes it; a failure to
# write only warns. The gate's output is kept for the gates whose counts are
# recorded: stderr merged into stdout, through tee inside the gate's own process
# group, and the wrapper exits with the gate's own status.
# The checkout's state (head, dirty flag, tree fingerprint) is taken before the gate starts, so
# the record names the head the gate ran on and says whether anything changed while it ran.
record_start=unknown
if [ "${AGENTIC_RECORD-1}" != 0 ]; then
    record_start=$("$here/gate-record.sh" state 2>/dev/null) || record_start=unknown
fi
# The start banner (#1331): the head and the tree state the gate starts on, so the gate's own
# output (and the saved log) says which commit it ran on. It lists the names git status
# shows for a dirty tree (never diff contents), at most start_status_max of them, and the
# tree fingerprint the record carries. Built from record_start, so it takes one git call
# only for a dirty tree, and none when the record is off (AGENTIC_RECORD=0).
start_status_max=20
start_banner=""
build_start_banner() {
    local head dirty tree names count shown line="gate.sh: start: $gate"
    [ "${AGENTIC_RECORD-1}" != 0 ] || return 0
    head=$(jq -r '.head // empty' <<<"$record_start" 2>/dev/null) || head=""
    if [ -z "$head" ]; then
        start_banner="$line head unknown (the tree state could not be read)"
        return 0
    fi
    dirty=$(jq -r '.dirty' <<<"$record_start" 2>/dev/null) || dirty=""
    if [ "$dirty" != true ]; then
        start_banner="$line head $head, clean tree"
        return 0
    fi
    tree=$(jq -r '.tree // "unknown"' <<<"$record_start" 2>/dev/null) || tree=unknown
    start_banner="$line head $head, dirty tree (fingerprint ${tree:0:12})"
    if names=$(agentic_git --no-optional-locks -c core.quotePath=false status --short --untracked-files=all 2>/dev/null); then
        count=$(grep -c . <<<"$names" || true)
        shown=$(head -n "$start_status_max" <<<"$names" | sed 's/^/gate.sh: start:   /')
        start_banner+=", $count changed file(s):"$'\n'"$shown"
        [ "$count" -le "$start_status_max" ] \
            || start_banner+=$'\n'"gate.sh: start:   ... and $((count - start_status_max)) more"
    else
        start_banner+=", the changed files could not be listed"
    fi
}
build_start_banner
gate_started=$(date +%s)
record_log=-
case "$gate" in
    test | test-ui | narrow | agentic | mcpjam | worker)
        # One log per invocation, never shared: mktemp makes a unique name, so two quick
        # runs at one head (gate-check.sh repeat) cannot truncate each other's output.
        if [ "${AGENTIC_RECORD-1}" != 0 ] \
            && record_path=$("$here/gate-record.sh" file "$(jq -r '.head // empty' <<<"$record_start" 2>/dev/null)" 2>/dev/null) \
            && record_log=$(mktemp --suffix=.log "${record_path%.jsonl}-$gate-XXXXXX" 2>/dev/null); then
            export AGENTIC_GATE_LOG=$record_log
            # No pipefail: a failing log sink (tee exits nonzero) must not change the gate's
            # status, so the wrapper exits with the gate's own status from PIPESTATUS, and tee
            # keeps copying to stdout when it cannot write the file (and `|| cat` drains what is
            # left if tee itself dies, so the gate never gets SIGPIPE). A log tee could not write
            # in full is removed, with a warning, so the record says its counts are unknown
            # (passes null) instead of counting part of the output.
            # tee appends: print_start_banner has already written the start lines to the log.
            # shellcheck disable=SC2016 # expanded by the inner bash
            cmd=(bash -c '"$@" 2>&1 | { tee -a -- "$AGENTIC_GATE_LOG" || {
                rm -f -- "$AGENTIC_GATE_LOG" 2>/dev/null
                echo "gate.sh: warning: the gate output could not be saved in full; the record has no test counts" >&2
                cat; }; }; exit "${PIPESTATUS[0]}"' gate-capture "${cmd[@]}")
        else
            # No log could be made: the record says the counts are unknown (passes null).
            record_log=unsaved
            [ "${AGENTIC_RECORD-1}" = 0 ] \
                || echo "gate.sh: warning: cannot save the gate output; the record will have no test counts" >&2
        fi
        ;;
esac
# print_start_banner: the start lines on stderr and, when the gate's output is saved, as the first
# lines of that log. It runs once the gate is known not to be skipped and before anything that
# can end gate.sh (the release and agentic suites that `test` runs first), so a failing
# prerequisite's output and log name the head too. Nothing else sees the banner: it is never
# put in the environment of a recipe.
print_start_banner() {
    [ -n "$start_banner" ] || return 0
    printf '%s\n' "$start_banner" >&2
    case "$record_log" in - | unsaved) ;; *) printf '%s\n' "$start_banner" >>"$record_log" 2>/dev/null || true ;; esac
}
record_gate() {
    local rc=0
    [ "${AGENTIC_RECORD-1}" != 0 ] || return 0
    AGENTIC_RECORD_START=$record_start "$here/gate-record.sh" gate "$gate" "$1" "$gate_started" "$(date +%s)" "$record_log" "${record_args[@]}" || rc=$?
    [ "$rc" = 0 ] || echo "gate.sh: warning: could not write the gate record (gate-record.sh exit $rc)" >&2
}

# The files the release suite (scripts/test_release.py, `just test-release`)
# reads or runs, as git pathspecs: the one list the docs point to (#1135). The
# suite copies the justfile, release.toml, scripts/release.py,
# scripts/release-prepare.sh, scripts/release-ship.sh and docs/operations.md into
# a fixture repository, reads the package version from Cargo.toml to rewrite the
# copied guide, and runs the justfile's recipes there. It stubs
# scripts/test-pg.sh, scripts/test-redis.sh and scripts/check-js.sh, so changes
# to those files cannot break it (a change to how the justfile calls them can,
# and that is the justfile).
release_paths=(
    justfile
    release.toml
    Cargo.toml
    docs/operations.md
    'scripts/release*'
    scripts/test_release.py
)

# The files the agentic suite (tools/agentic/tests/run.sh, `just test-agentic`)
# tests: the whole tools/agentic directory, tests included (#1221). The suite
# runs gate.sh only in throwaway repositories with a stub `just`, never `test`
# for real, so running it from `gate.sh test` is not recursive.
agentic_paths=(
    tools/agentic
)

# resolve_repo_lookup: finds the repository root and the merge base with
# origin/main once per gate.sh run (#1298), however many suites ask, so a stalled
# git costs one round of AGENTIC_CALL_TIMEOUT instead of one per suite. A failed
# lookup is cached too. Sets repo_top and repo_base, and repo_lookup_reason, which
# is empty on success and otherwise the line gate.sh prints (fail closed: the
# suite runs). Run it in the current shell, never in $(...), or the cache is lost.
repo_lookup_done=0 repo_top="" repo_base="" repo_lookup_reason=""
resolve_repo_lookup() {
    local status=0
    [ "$repo_lookup_done" = 0 ] || return 0
    repo_lookup_done=1
    # The pathspecs are relative to the repository root, whatever the caller's
    # directory (just finds the justfile from a subdirectory too).
    repo_top=$(agentic_git rev-parse --show-toplevel 2>/dev/null) || status=$?
    if [ "$status" != 0 ] || [ -z "$repo_top" ]; then
        suite_git_failed "$status" "find the repository root"
        repo_lookup_reason=$suite_reason
        return 0
    fi
    repo_base=$(agentic_git merge-base HEAD origin/main 2>/dev/null) || status=$?
    if [ "$status" != 0 ] || [ -z "$repo_base" ]; then
        if [ "$status" = 124 ]; then
            suite_git_failed "$status" "find the merge base"
        else
            suite_reason="no merge base with origin/main, so running it to be safe"
        fi
        repo_lookup_reason=$suite_reason
    fi
}

# suite_needed <reason when not needed> <pathspec>...: succeeds when a suite that
# reads those files must run before `test` (the release suite, the agentic suite).
# The root and merge base come from resolve_repo_lookup, once per run. It fails
# closed: when the repository root or the merge base with origin/main
# cannot be found, git cannot list the changes, or a git call does not answer
# within AGENTIC_CALL_TIMEOUT (60 s each), it says so and runs the suite. Every
# git call is bounded and captured to files (agentic_git, #1191): a bare
# `$(git ...)` would hang gate.sh on a stalled filesystem before any bounded step
# started. Sets suite_reason to the line gate.sh prints.
suite_needed() {
    local none_reason=$1 changed untracked status=0
    shift
    resolve_repo_lookup
    if [ -n "$repo_lookup_reason" ]; then
        suite_reason=$repo_lookup_reason
        return 0
    fi
    local top=$repo_top base=$repo_base
    # Committed, staged and unstaged changes against the merge base, then new files.
    changed=$(agentic_git -C "$top" diff --name-only "$base" -- "$@" 2>/dev/null) || status=$?
    if [ "$status" = 0 ]; then
        untracked=$(agentic_git -C "$top" ls-files --others --exclude-standard -- "$@" 2>/dev/null) || status=$?
    fi
    if [ "$status" != 0 ]; then
        suite_git_failed "$status" "list the changes"
        return 0
    fi
    if [ -n "$changed$untracked" ]; then
        suite_reason="the change touches $(printf '%s\n%s\n' "$changed" "$untracked" | sed '/^$/d' | head -n 1)"
        return 0
    fi
    suite_reason=$none_reason
    return 1
}

# suite_git_failed <status> <what>: suite_reason for a git call that failed
# (status 124: it did not answer in time).
suite_git_failed() {
    if [ "$1" = 124 ]; then
        suite_reason="git did not answer in time to $2, so running it to be safe"
    else
        suite_reason="git could not $2, so running it to be safe"
    fi
}

# Docs-only changes. A change against origin/main whose every file is prose
# (docs_extensions) or claims.json cannot change what the build and test gates
# check, so those gates (docs_skippable_gates) skip it: they exit 0 at once, without
# the lock or the seed, and their record says `skipped: "docs-only"`. The release
# and agentic gates still run when asked: they are seconds long and read their own
# files. Prose that a test or the release suite reads is not docs here
# (docs_tested_paths): the test fixtures under src/ and tests/, the skills that
# tests/skills.rs checks, the generated tool reference that src/mcp/reference.rs
# compares, and docs/operations.md, which the release suite and a test read.
# The change is the committed, staged, unstaged and untracked files against the
# merge base with origin/main. It fails closed: no change at all, a merge base or
# listing git cannot give, or a name git quotes means the gate runs.
# AGENTIC_DOCS_SKIP=0 turns the skip off (gate-check.sh always does, since its
# checks exist to run the gate; the agentic tests do too, except the ones for it).
#
# Tooling-only changes. A change whose files are all docs (as above) or tooling
# (tooling_paths: this directory and .github/), with at least one tooling file,
# cannot change what the Rust, JavaScript and MCP gates check either: none of them
# reads those files (fmt and lint check Rust and the embedded JavaScript only). So
# the same gates skip it, recorded as `skipped: "tooling-only"`, except `test`:
# it still runs the agentic suite (and the release suite) first, as for any
# change that touches them, and skips only the Rust run after them, so its
# record holds the suite's verdict. AGENTIC_DOCS_SKIP=0 turns this off too.
docs_skippable_gates=" fmt lint dylint narrow test test-ui worker mcpjam build-release "
tooling_paths=(
    'tools/agentic/*'
    '.github/*'
)
docs_extensions=(md markdown txt rst adoc doc docx)
docs_tested_paths=(
    'src/*'
    'tests/*'
    'migrations/*'
    'skills/*'
    docs/reference/tools.md
    docs/operations.md
)

# is_docs_path <path>: succeeds when <path> is prose no gate tests, or claims.json.
is_docs_path() {
    local path=$1 pattern extension
    [ "$path" != claims.json ] || return 0
    for pattern in "${docs_tested_paths[@]}"; do
        # shellcheck disable=SC2254 # the patterns are globs on purpose
        case "$path" in $pattern) return 1 ;; esac
    done
    extension=${path##*.}
    [ "$extension" != "$path" ] || return 1
    extension=${extension,,}
    for pattern in "${docs_extensions[@]}"; do
        [ "$extension" != "$pattern" ] || return 0
    done
    return 1
}

# is_tooling_path <path>: succeeds when <path> is under tooling_paths.
is_tooling_path() {
    local pattern
    for pattern in "${tooling_paths[@]}"; do
        # shellcheck disable=SC2254 # the patterns are globs on purpose
        case "$1" in $pattern) return 0 ;; esac
    done
    return 1
}

# classify_change: sets skip_kind to docs-only or tooling-only when the change
# against origin/main is one (see above), else to "" (the gate runs), and
# docs_reason to the line gate.sh prints either way.
classify_change() {
    local changed untracked status=0 path count=0 first="" tooling=0
    skip_kind=""
    resolve_repo_lookup
    if [ -n "$repo_lookup_reason" ]; then
        docs_reason="cannot tell whether the change is docs or tooling only"
        return 0
    fi
    changed=$(agentic_git -C "$repo_top" -c core.quotePath=false diff --name-only --no-renames \
        "$repo_base" 2>/dev/null) || status=$?
    if [ "$status" = 0 ]; then
        untracked=$(agentic_git -C "$repo_top" -c core.quotePath=false ls-files --others \
            --exclude-standard 2>/dev/null) || status=$?
    fi
    if [ "$status" != 0 ]; then
        docs_reason="cannot tell whether the change is docs or tooling only"
        return 0
    fi
    while IFS= read -r path; do
        [ -n "$path" ] || continue
        # Prose counts as docs wherever it is, so a tools/agentic/*.md change alone is docs only.
        if is_docs_path "$path"; then
            :
        elif is_tooling_path "$path"; then
            tooling=1
        else
            docs_reason="the change touches $path, which is not docs or tooling only"
            return 0
        fi
        count=$((count + 1))
        [ -n "$first" ] || first=$path
    done <<<"$changed"$'\n'"$untracked"
    if [ "$count" = 0 ]; then
        docs_reason="no change against origin/main"
        return 0
    fi
    if [ "$tooling" = 1 ]; then
        skip_kind="tooling-only"
        docs_reason="the change against origin/main is tooling only ($count file(s), such as $first)"
    else
        skip_kind="docs-only"
        docs_reason="the change against origin/main is docs only ($count file(s), such as $first)"
    fi
}

# skip_gate: ends gate.sh as a skipped gate (exit 0, a record with `skipped`).
skip_gate() {
    echo "gate.sh: skipping $gate: $docs_reason" >&2
    # Nothing ran, so there is no output to keep and no counts.
    [ "$record_log" = - ] || [ "$record_log" = unsaved ] || rm -f -- "$record_log"
    record_log=-
    export AGENTIC_RECORD_SKIPPED=$skip_kind
    record_gate 0
    exit 0
}

# test_after_suites=1: a tooling-only `test` runs its suites, then skips the Rust run.
test_after_suites=0
if [ "${AGENTIC_DOCS_SKIP:-1}" != 0 ] && [[ "$docs_skippable_gates" == *" $gate "* ]]; then
    classify_change
    if [ "$skip_kind" = tooling-only ] && [ "$gate" = test ]; then
        test_after_suites=1
        echo "gate.sh: test runs only its suites: $docs_reason" >&2
    elif [ -n "$skip_kind" ]; then
        skip_gate
    else
        echo "gate.sh: running $gate: $docs_reason" >&2
    fi
fi

# Not skipped from here on (a tooling-only `test` still runs its suites), so the gate's output
# starts with the head and tree state, before any suite that can fail it.
print_start_banner

# A new worktree has no cargo build dir, so its first build compiles every
# dependency. If a seeding command is installed (AGENTIC_SEED_CMD, default
# `cargo-warm`: a machine-local tool, not part of this repository), gates that
# build run `<cmd> seed .` first, which copies a warm build of main into the
# build dir when there is none yet. It is optional and best effort: when the
# command is missing nothing happens, and when it fails the gate builds from
# scratch as before. An empty AGENTIC_SEED_CMD turns it off.
# report_seeded_dylint_units (#1471): after the seed step of a dylint gate, one stderr
# line says how many units in the cargo build dir have "dylint" in their name (found
# at most 4 levels down; the first 10 distinct names are listed), so the dylint log
# records whether the seed holds any. Best effort: the line says why when the build
# dir cannot be found, and the gate's status is never changed. The line starts
# `gate.sh: seeded build dir`, so it is not the timing line (`gate.sh: <gate> waited...`).
report_seeded_dylint_units() {
    local meta dir names count shown find_rc=0
    meta=$(mktemp "${TMPDIR:-/tmp}/gate-seed-meta.XXXXXX") || return 0
    agentic_kill_after=5
    if agentic_run_bounded 30 cargo metadata --format-version 1 --no-deps >"$meta" 2>/dev/null \
        && dir=$(jq -r '.build_directory // empty' "$meta" 2>/dev/null) && [ -d "$dir" ]; then
        # find's status is taken on its own, so an unreadable subdirectory or an entry that
        # vanishes mid-walk gives an "incomplete" line, never a count, and never ends gate.sh
        # under `set -e` (this function is the last command of an `||` list, where errexit
        # is not suppressed for the commands inside it).
        find "$dir" -maxdepth 4 -iname '*dylint*' -printf '%f\n' >"$meta" 2>/dev/null || find_rc=$?
        if [ "$find_rc" != 0 ]; then
            echo "gate.sh: seeded build dir for dylint: listing incomplete (find exit $find_rc), no count for $dir" >&2
        else
            names=$(sort -u "$meta" 2>/dev/null) || names=""
            count=$(grep -c . <<<"$names" || true)
            shown=$(head -n 10 <<<"$names" | paste -sd' ') || shown=""
            echo "gate.sh: seeded build dir for dylint: $count dylint unit name(s) in $dir${shown:+: $shown}" >&2
        fi
    else
        echo "gate.sh: seeded build dir for dylint: cannot list it (no cargo build directory)" >&2
    fi
    rm -f -- "$meta"
    return 0
}

seed_cmd=${AGENTIC_SEED_CMD-cargo-warm}
seed_s=""
case "$gate" in
    fmt | worker | release | agentic) ;;
    *)
        if [ "$test_after_suites" = 0 ] && [ -n "$seed_cmd" ] && command -v "$seed_cmd" >/dev/null 2>&1; then
            agentic_kill_after=5
            seed_from=$SECONDS
            agentic_run_bounded 300 "$seed_cmd" seed . \
                || echo "gate.sh: '$seed_cmd seed' failed; building from scratch" >&2
            seed_s=$((SECONDS - seed_from))
            [ "$gate" != dylint ] || report_seeded_dylint_units
        fi
        ;;
esac

# limit_seconds <limit>: a limit such as 90, 90s, 30m or 2h, in seconds.
limit_seconds() {
    local unit number
    case "$1" in
        *[0-9]s | *[0-9]) unit=1 ;;
        *[0-9]m) unit=60 ;;
        *[0-9]h) unit=3600 ;;
        *) echo "gate.sh: bad limit '$1' (use N, Ns, Nm or Nh)" >&2; exit 2 ;;
    esac
    number=${1%[smh]}
    [[ "$number" =~ ^[0-9]+$ ]] || { echo "gate.sh: bad limit '$1'" >&2; exit 2; }
    echo $((number * unit))
}
limit_s=$(limit_seconds "$limit")

# lib.sh's agentic_run_bounded runs the gate in its own process group and
# empties that group on every exit; the grace period here is the gate's.
agentic_kill_after=$kill_after
status=0
agentic_timed_out=0
lock_timed_out=0
waited_s=""
ran_s=""

# print_timing <exit code>: the one summary line (see "Timing" above).
print_timing() {
    local parts=()
    [ -z "$waited_s" ] || parts+=("waited $waited_s s for the lock")
    [ -z "$seed_s" ] || parts+=("seed $seed_s s")
    [ -z "$ran_s" ] || parts+=("ran $ran_s s")
    local line="gate.sh: $gate" part sep=" "
    for part in "${parts[@]}"; do
        line+="$sep$part"
        sep=", "
    done
    echo "$line (exit $1)" >&2
}
# run_suite_before_test <name> <recipe> <limit> <none-reason> <pathspec>...: the
# release suite (#1135) or the agentic suite (#1221) before `test`, in seconds
# and without the lock, so a broken tool fails before the 75-minute run. It is
# bounded by that suite's own gate limit, and its failure is the gate's failure.
run_suite_before_test() {
    local name=$1 recipe=$2 limit_text=$3 none_reason=$4 suite_limit_s suite_status=0
    shift 4
    if suite_needed "$none_reason" "$@"; then
        echo "gate.sh: running the $name suite before test: $suite_reason" >&2
        suite_limit_s=$(limit_seconds "$limit_text")
        agentic_run_bounded "$suite_limit_s" just "$recipe" || suite_status=$?
        if [ "$suite_status" != 0 ]; then
            echo "gate.sh: the $name suite failed (exit $suite_status), so test did not run" >&2
            [ "$suite_status" != 137 ] || suite_status=124
            print_timing "$suite_status"
            record_gate "$suite_status"
            exit "$suite_status"
        fi
        echo "gate.sh: the $name suite passed" >&2
    else
        echo "gate.sh: skipping the $name suite: $suite_reason" >&2
    fi
}
if [ "$gate" = test ]; then
    run_suite_before_test agentic test-agentic "${AGENTIC_TIMEOUT_AGENTIC:-5m}" \
        "no tools/agentic change against origin/main" "${agentic_paths[@]}"
    run_suite_before_test release test-release "${AGENTIC_TIMEOUT_RELEASE:-5m}" \
        "no justfile, Cargo.toml, release or operations guide change against origin/main" \
        "${release_paths[@]}"
    [ "$test_after_suites" = 0 ] || skip_gate
fi
if [ "$locked" = 1 ]; then
    # gate.sh holds the lock itself, on fd 9, from before the gate starts until
    # its process group is empty, cleanup included. The gate never inherits
    # it: `9>&-` below closes fd 9 for everything agentic_run_bounded starts
    # (bash keeps its own copy close-on-exec), so a daemon the gate starts,
    # which leaves the group with setsid and escapes the cleanup (sccache's
    # server), cannot keep the lock after gate.sh returns.
    exec 9>>"$lock"
    waited_from=$SECONDS
    # A lock wait that runs out is a hang too: the holder is stuck.
    if flock -w "$limit_s" 9; then
        waited_s=$((SECONDS - waited_from))
        # The limit counts the wait.
        limit_s=$((limit_s - waited_s))
        [ "$limit_s" -ge 1 ] || limit_s=1
        ran_from=$SECONDS
        agentic_run_bounded "$limit_s" "${cmd[@]}" 9>&- || status=$?
        ran_s=$((SECONDS - ran_from))
    else
        waited_s=$((SECONDS - waited_from))
        lock_timed_out=1
        status=124
    fi
else
    ran_from=$SECONDS
    agentic_run_bounded "$limit_s" "${cmd[@]}" || status=$?
    ran_s=$((SECONDS - ran_from))
fi
if [ "$status" = 124 ] || [ "$status" = 137 ]; then
    if [ "$lock_timed_out" = 1 ]; then
        reason="waited its ${limit} limit for the gate lock (another gate is stuck holding it)"
    elif [ "$agentic_timed_out" = 1 ]; then
        reason="hit its ${limit} limit"
    else
        reason="was killed or timed out (exit $status)"
    fi
    cat >&2 <<EOF
gate.sh: '$gate' $reason. Treat this as a HANG, not a failure:
  - run the suspect tests alone with: tools/agentic/gate.sh narrow <filter> -- --test-threads=1
  - in the test's Postgres container, check lock waits:
      SELECT pid, state, wait_event_type, left(query, 120) FROM pg_stat_activity;
  - any test that holds a lock or waits on another task must wrap the wait in
    tokio::time::timeout and fail with a message naming what it waited for.
EOF
    print_timing 124
    record_gate 124
    exit 124
fi
print_timing "$status"
record_gate "$status"
exit "$status"
