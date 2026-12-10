#!/usr/bin/env bash
# gate-record.sh <subcommand> ...
#
# Writes the result record of a gate run (#1397), so a PR's Validation section
# can cite a file instead of retyped counts, and an audit can check them
# against the head commit. gate.sh and gate-check.sh call it; you rarely need to.
#
# Every record is one JSON object on one line (JSON lines), appended to
#   <worktree>/target/gate-records/<first 12 of HEAD>.jsonl
# (AGENTIC_RECORD_DIR replaces the directory), so every gate run against one
# head lands in one file. Each record has the head SHA and whether the tree was
# dirty (a tracked file changed or an untracked file not ignored by git), the
# environment that steers the tests (NEXTEST_TEST_THREADS, OKF_TEST_STORE) and
# the toolchain versions. Nothing secret is recorded: only those variables, never
# the whole environment.
#
#   file                      print the record file's path (creates its directory)
#   parse <log> [gate]        print the gate output's test counts as a JSON array of
#                             passes (see "Counts" below); with
#                             the gate name `test`, two nextest passes are named same and separate
#   gate <gate> <exit> <start-epoch> <end-epoch> <log|-> [arg...]
#                             append the record of one gate run, and print the summary
#                             line (plus one `gate.sh: FLAKY <name>` line per flaky
#                             test) on stderr. <log> is the gate's captured output, or -
#   append                    append the JSON object on stdin, adding the head, the dirty
#                             flag and the environment (gate-check.sh's records)
#
# Counts. A `just test` run prints one nextest summary per OKF_TEST_STORE mode
# (same, then separate), each followed by that mode's doctest results. The parser
# starts a pass at every nextest `Summary` line and adds the `test result:` lines
# that follow to the doctests of that pass. Flaky tests are the `TRY n PASS` (n >= 2)
# and `FLAKY n/m` lines before the summary, failed tests the names on a `FAIL` or
# `TIMEOUT` line (any try) that never passed on a retry. A log with no nextest summary but `test result:` lines (cargo test) is one
# pass named "cargo test". A log with neither has no passes, and the exit code is
# then the only count: a build failure shows as exit 101 and no passes.
#
# Exit status: 0 when the record was written; 1 when it could not be (gate.sh
# warns and keeps the gate's own status); 2 for a usage error.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

# record_file: the path of this head's record file; creates its directory.
record_file() {
    local top dir head
    top=$(agentic_git rev-parse --show-toplevel) || return 1
    head=$(agentic_git rev-parse HEAD) || return 1
    dir=${AGENTIC_RECORD_DIR:-$top/target/gate-records}
    mkdir -p "$dir"
    printf '%s/%s.jsonl\n' "$dir" "${head:0:12}"
}

# parse_counts <log>: JSON array of passes (see "Counts" above).
parse_counts() {
    # The ANSI colour codes nextest prints on a terminal are stripped first.
    sed $'s/\x1b\\[[0-9;]*m//g' -- "$1" | awk '
        function num(text, word,    m) {
            if (match(text, "[0-9]+ " word)) { m = substr(text, RSTART, RLENGTH); sub(/ .*/, "", m); return m + 0 }
            return 0
        }
        function flush(label) {
            if (!open) return
            print label "\t" run "\t" passed "\t" failed "\t" skipped "\t" flaky "\t" slow "\t" \
                  docs "\t" dpassed "\t" dfailed "\t" dignored "\t" flaky_names "\t" failed_names
            open = 0
        }
        function reset() {
            run = passed = failed = skipped = flaky = slow = 0
            docs = dpassed = dfailed = dignored = 0
            open = 1
        }
        function add(list, name) { return list == "" ? name : list "|" name }
        BEGIN { OFS = "\t" }
        # A name is what follows the "[  1.234s]" timing, without nextest'"'"'s "(3/10)" counter.
        function name_of(line) { sub(/^.*\] +/, "", line); sub(/^\([^)]*\) +/, "", line); return line }
        /^ *TRY [2-9][0-9]* PASS +\[/ || /^ *FLAKY +[0-9]+\/[0-9]+ +\[/ {
            f = name_of($0); if (!(f in seen_flaky)) { seen_flaky[f] = 1; pend_flaky = add(pend_flaky, f) } next }
        # Any failing try; a name that later passed on a retry is flaky, not failed.
        /^ *(TRY [0-9]+ )?(FAIL|TIMEOUT|EXEC-FAIL|SIGABRT|SIGSEGV|LEAK-FAIL) +([0-9]+\/[0-9]+ +)?\[/ {
            f = name_of($0); if (!(f in seen_fail)) { seen_fail[f] = 1; fail_order[++nfail] = f } next }
        /^ *Summary +\[.*\] +[0-9]+ tests? run:/ {
            flush(label)
            reset()
            label = "nextest"
            split($0, parts, / tests? run:/)
            n = split(parts[1], tokens, / +/); run = tokens[n] + 0
            passed = num(parts[2], "passed"); failed = num(parts[2], "failed")
            skipped = num(parts[2], "skipped"); flaky = num(parts[2], "flaky"); slow = num(parts[2], "slow")
            flaky_names = pend_flaky; failed_names = ""
            for (k = 1; k <= nfail; k++) if (!(fail_order[k] in seen_flaky)) failed_names = add(failed_names, fail_order[k])
            pend_flaky = ""; nfail = 0; delete seen_flaky; delete seen_fail; delete fail_order
            next
        }
        /^test result: (ok|FAILED)\. [0-9]+ passed;/ {
            if (!open) { reset(); label = "cargo test"; docs = 0; plain = 1 }
            p = num($0, "passed"); fl = num($0, "failed"); ig = num($0, "ignored")
            if (plain) { run += p + fl; passed += p; failed += fl; skipped += ig }
            else { docs = 1; dpassed += p; dfailed += fl; dignored += ig }
            next
        }
        END { flush(label) }
    ' | jq -R -s -c '
        split("\n") | map(select(length > 0) | split("\t")) | to_entries | map(
            .key as $i | .value as $v
            | {label: $v[0], run: ($v[1]|tonumber), passed: ($v[2]|tonumber), failed: ($v[3]|tonumber),
               skipped: ($v[4]|tonumber), flaky: ($v[5]|tonumber), slow: ($v[6]|tonumber),
               doctests: (if $v[7] == "1" then {passed: ($v[8]|tonumber), failed: ($v[9]|tonumber),
                                                ignored: ($v[10]|tonumber)} else null end),
               flaky_tests: ($v[11] // "" | if . == "" then [] else split("|") end),
               failed_tests: ($v[12] // "" | if . == "" then [] else split("|") end)})'
}

# name_modes <gate> <passes-json>: gives each pass its mode. `just test` runs the
# store modes same, then separate, so two nextest passes of the test gate are named
# that way; any other pass is "pass N" (nextest) or keeps "cargo test".
name_modes() {
    jq -c --arg gate "$1" '
        (map(select(.label == "nextest")) | length) as $n
        | to_entries | map(
            .key as $i | .value
            | .mode = (if .label == "cargo test" then "cargo test"
                       elif $gate == "test" and $n == 2 then (["same", "separate"][$i])
                       else "pass \($i + 1)" end)
            | del(.label))' <<<"$2"
}

# env_json: head, dirty flag and the environment that steers the tests.
env_json() {
    local head status_out dirty=false
    head=$(agentic_git rev-parse HEAD) || return 1
    status_out=$(agentic_git status --porcelain) || return 1
    [ -z "$status_out" ] || dirty=true
    local rustc cargo nextest
    rustc=$(agentic_bounded_call rustc --version 2>/dev/null | head -n 1) || rustc=""
    cargo=$(agentic_bounded_call cargo --version 2>/dev/null | head -n 1) || cargo=""
    nextest=$(agentic_bounded_call cargo nextest --version 2>/dev/null | head -n 1) || nextest=""
    jq -n -c --arg head "$head" --argjson dirty "$dirty" \
        --arg threads "${NEXTEST_TEST_THREADS-}" --argjson threads_set "$([ -n "${NEXTEST_TEST_THREADS+x}" ] && echo true || echo false)" \
        --arg store "${OKF_TEST_STORE-}" --argjson store_set "$([ -n "${OKF_TEST_STORE+x}" ] && echo true || echo false)" \
        --arg rustc "$rustc" --arg cargo "$cargo" --arg nextest "$nextest" \
        --arg build_toolchain "${AGENTIC_RECORD_TOOLCHAIN-}" '
        {head: $head, dirty: $dirty,
         env: {NEXTEST_TEST_THREADS: (if $threads_set then $threads else null end),
               OKF_TEST_STORE: (if $store_set then $store else null end),
               rustc: (if $rustc == "" then "unknown" else $rustc end),
               cargo: (if $cargo == "" then "unknown" else $cargo end),
               nextest: (if $nextest == "" then "unknown" else $nextest end),
               build_toolchain: (if $build_toolchain == "" then null else $build_toolchain end)}}'
}

iso() { date -u -d "@$1" +%Y-%m-%dT%H:%M:%SZ; }

# append_line <json>: appends one record to the head's file.
append_line() {
    local file
    file=$(record_file) || return 1
    printf '%s\n' "$1" >>"$file"
}

cmd_gate() {
    local gate=$1 exit_code=$2 start=$3 end=$4 log=$5 passes='[]' base record file
    shift 5
    if [ "$log" != - ] && [ -r "$log" ]; then
        passes=$(parse_counts "$log")
        passes=$(name_modes "$gate" "$passes")
    fi
    base=$(env_json) || return 1
    record=$(jq -c -n --argjson base "$base" --arg gate "$gate" --argjson exit "$exit_code" \
        --arg start "$(iso "$start")" --arg end "$(iso "$end")" --argjson seconds "$((end - start))" \
        --argjson passes "$passes" --arg log "$([ "$log" = - ] && echo "" || echo "$log")" \
        --args '$base + {kind: "gate", gate: $gate, args: $ARGS.positional, exit: $exit, start: $start,
                         end: $end, seconds: $seconds, passes: $passes,
                         log: (if $log == "" then null else $log end)}' -- "$@")
    append_line "$record" || return 1
    file=$(record_file)
    summary_line "$record" "$file" >&2
    jq -r '.passes[] | .flaky_tests[] ' <<<"$record" | while IFS= read -r name; do
        echo "gate.sh: FLAKY $name" >&2
    done
}

# summary_line <record> <file>: the one line printed per gate run.
summary_line() {
    jq -r --arg file "$2" '
        "gate.sh: record: \(.gate) head \(.head[0:12])\(if .dirty then " (dirty tree)" else "" end) exit \(.exit)"
        + (if (.passes | length) == 0 then ", no test counts"
           else ", " + (.passes | map("\(.mode) \(.run) run \(.passed) passed \(.failed) failed \(.skipped) skipped \(.flaky) flaky") | join("; ")) end)
        + " -> \($file)"' <<<"$1"
}

cmd_append() {
    local body base
    body=$(cat)
    jq -e 'type == "object"' >/dev/null <<<"$body" || { echo "gate-record.sh: append wants a JSON object on stdin" >&2; return 2; }
    base=$(env_json) || return 1
    append_line "$(jq -c -n --argjson base "$base" --argjson body "$body" '$base + $body')"
}

sub=${1:-}
[ -n "$sub" ] || { echo "usage: gate-record.sh file|parse|gate|append ..." >&2; exit 2; }
shift
case "$sub" in
    file) record_file ;;
    parse) { [ $# = 1 ] || [ $# = 2 ]; } || { echo "usage: gate-record.sh parse <log> [gate]" >&2; exit 2; }
           name_modes "${2:-}" "$(parse_counts "$1")" ;;
    gate) [ $# -ge 5 ] || { echo "usage: gate-record.sh gate <gate> <exit> <start> <end> <log|-> [arg...]" >&2; exit 2; }
          cmd_gate "$@" ;;
    append) cmd_append ;;
    *) echo "gate-record.sh: unknown subcommand '$sub'" >&2; exit 2 ;;
esac
