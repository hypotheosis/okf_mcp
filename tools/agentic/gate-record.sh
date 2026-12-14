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
# Head and tree during the run. gate.sh and gate-check.sh take the checkout's state
# (`state`) before the gate starts and hand it over in AGENTIC_RECORD_START. The
# record's `head` and `dirty` are that state (the record lands in that head's file);
# `head_at_end` and `dirty_at_end` are the state when the record is written; and
# `changed_during_run` is true when HEAD, the dirty flag or the dirty tree's
# contents differ between the two (a commit, checkout, merge or edit while the gate
# ran), false when they match, and null when that cannot be told: the start state is
# unknown (AGENTIC_RECORD_START unset or unreadable), or a dirty tree's fingerprint could not
# be taken at the start or the end (see tree_state). A failed fingerprint never stops the
# record; only git failing to name the worktree, HEAD or the status at the end does (the
# writer then warns and writes nothing). Only a record with `dirty` false and
# `changed_during_run` false validates its head; the summary line and a warning say
# when a record does not.
#
#   file [head]               print the record file's path for HEAD (or <head>; creates
#                             its directory)
#   state                     print the checkout's state as JSON: {head, dirty, tree},
#                             where tree fingerprints every change from HEAD ("" if
#                             clean, null if it cannot be taken; see tree_state)
#   parse <log> [gate]        print the gate output's test counts as a JSON array of
#                             passes (see "Counts" below); with
#                             the gate name `test`, two nextest passes are named same and separate
#   gate <gate> <exit> <start-epoch> <end-epoch> <log|-> [arg...]
#                             append the record of one gate run, and print the summary
#                             line (plus one `gate.sh: FLAKY <name>` line per flaky
#                             test) on stderr. <log> is the gate's captured output, or -
#                             for a gate whose output is not kept (passes []); a <log>
#                             that cannot be read or parsed gives passes null. The
#                             record's `skipped` is AGENTIC_RECORD_SKIPPED (gate.sh sets
#                             it to docs-only or tooling-only for a gate it skipped), else null
#   append                    append the JSON object on stdin, adding the head, the dirty
#                             flag, the start/end comparison and the environment
#                             (gate-check.sh's records)
#
# Counts. A `just test` run prints one nextest summary per OKF_TEST_STORE mode
# (same, then separate), each followed by that mode's doctest results. The parser
# starts a pass at every nextest `Summary` line and adds the `test result:` lines
# that follow to the doctests of that pass. Flaky tests are the `TRY n PASS` (n >= 2)
# and `FLAKY n/m` lines before the summary, failed tests the names on a `FAIL` or
# `TIMEOUT` line (any try) that never passed on a retry. After its summary nextest
# repeats the failed and flaky tests (a recap); those lines are not counted again.
# A run's events count from its `Starting N tests across ...` line (the run boundary,
# which also drops anything pending from an earlier run that printed no summary) or,
# for the first run, from the top of the log, up to its summary. A log with no nextest summary but `test result:` lines (cargo test) is one
# pass named "cargo test". A log with neither has no passes, and the exit code is
# then the only count: a build failure shows as exit 101 and no passes.
#
# Suite gates. The `agentic`, `mcpjam` and `worker` gates keep their output too and are
# parsed by the gate name (never for `test`, whose log also holds the worker run's node
# output). Each gives one pass whose mode is the suite (`agentic`, `vitest`, `node test`),
# from the suite's own summary line: tools/agentic/tests/run.sh's `N passed, M failed (jobs: J)`
# (run = N + M, failed names from its `FAIL <name>` lines); vitest's `Tests  1 failed | 11 passed
# | 2 skipped (14)` (run = the total in parentheses, skipped includes todo, failed names from
# its ` FAIL  <file> > <test>` lines); node:test's `ℹ tests N` / `pass` / `fail` / `cancelled`
# / `skipped` / `todo` lines (`# tests N` on Node 18; failed includes cancelled, skipped
# includes todo). A log with no such line (the suite did not run or died first) has no
# passes ([]), the exit code then being the only count.
#
# Exit status: 0 when the record was written; 1 when it could not be (gate.sh
# warns and keeps the gate's own status); 2 for a usage error.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

# record_file [head]: the path of the record file of <head> (default HEAD); creates its directory.
record_file() {
    local top dir head=${1:-}
    top=$(agentic_git rev-parse --show-toplevel) || return 1
    [ -n "$head" ] || head=$(agentic_git rev-parse HEAD) || return 1
    dir=${AGENTIC_RECORD_DIR:-$top/target/gate-records}
    mkdir -p "$dir"
    printf '%s/%s.jsonl\n' "$dir" "${head:0:12}"
}

# parse_counts <log>: JSON array of passes (see "Counts" above).
parse_counts() {
    case "${2:-}" in
        agentic | mcpjam | worker) parse_suite "$1" "$2"; return ;;
    esac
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
        # forget_events: drops the flaky and failed names gathered for a run not yet summarised.
        function forget_events() { pend_flaky = ""; nfail = 0; delete seen_flaky; delete seen_fail; delete fail_order }
        BEGIN { OFS = "\t" }
        # A name is what follows the "[  1.234s]" timing, without nextest'"'"'s "(3/10)" counter.
        function name_of(line) { sub(/^.*\] +/, "", line); sub(/^\([^)]*\) +/, "", line); return line }
        # A new nextest run: the recap of the previous one (if any) is over.
        /^ *Starting +[0-9]+ tests? across / { in_recap = 0; forget_events(); next }
        !in_recap && (/^ *TRY [2-9][0-9]* PASS +\[/ || /^ *FLAKY +[0-9]+\/[0-9]+ +\[/) {
            f = name_of($0); if (!(f in seen_flaky)) { seen_flaky[f] = 1; pend_flaky = add(pend_flaky, f) } next }
        # Any failing try; a name that later passed on a retry is flaky, not failed.
        !in_recap && /^ *(TRY [0-9]+ )?(FAIL|TIMEOUT|EXEC-FAIL|SIGABRT|SIGSEGV|LEAK-FAIL) +([0-9]+\/[0-9]+ +)?\[/ {
            f = name_of($0); if (!(f in seen_fail)) { seen_fail[f] = 1; fail_order[++nfail] = f } next }
        /^ *Summary +\[.*\] +[0-9]+ tests? run:/ {
            flush(label)
            reset()
            label = "nextest"
            # What nextest prints from here to the next run'"'"'s Starting line is its recap.
            in_recap = 1
            split($0, parts, / tests? run:/)
            n = split(parts[1], tokens, / +/); run = tokens[n] + 0
            passed = num(parts[2], "passed"); failed = num(parts[2], "failed")
            skipped = num(parts[2], "skipped"); flaky = num(parts[2], "flaky"); slow = num(parts[2], "slow")
            flaky_names = pend_flaky; failed_names = ""
            for (k = 1; k <= nfail; k++) if (!(fail_order[k] in seen_flaky)) failed_names = add(failed_names, fail_order[k])
            forget_events()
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

# parse_suite <log> <gate>: JSON array with the one pass of a shell, vitest or node:test suite
# (see "Suite gates" above), or [] when the log has no summary line. The suite's own line is
# the last of its kind in the log, so a rerun printed after another counts alone. Failed tests
# are the names on the suite's own failure lines.
parse_suite() {
    local kind
    case "$2" in
        agentic) kind=shell ;;
        mcpjam) kind=vitest ;;
        *) kind=node ;;
    esac
    sed $'s/\x1b\\[[0-9;]*m//g' -- "$1" | awk -v kind="$kind" '
        function num(text, word,    m) {
            if (match(text, "[0-9]+ " word)) { m = substr(text, RSTART, RLENGTH); sub(/ .*/, "", m); return m + 0 }
            return 0
        }
        function note_fail(name) { if (!(name in seen)) { seen[name] = 1; names = names == "" ? name : names "|" name } }
        kind == "shell" && /^FAIL [^ ]+$/ { note_fail($2) }
        kind == "shell" && /^[0-9]+ passed, [0-9]+ failed \(jobs: [0-9]+\)$/ {
            found = 1; passed = $1 + 0; failed = $3 + 0; skipped = 0; run = passed + failed
        }
        kind == "vitest" && /^ *FAIL  / { n = $0; sub(/^ *FAIL  +/, "", n); note_fail(n) }
        kind == "vitest" && /^ *Tests  +([0-9]+ [a-z]+ *\|? *)+\([0-9]+\)$/ {
            found = 1; passed = num($0, "passed"); failed = num($0, "failed")
            skipped = num($0, "skipped") + num($0, "todo")
            t = $0; sub(/^.*\(/, "", t); sub(/\).*/, "", t); run = t + 0
        }
        kind == "node" && /^(ℹ|#) tests [0-9]+$/ { found = 1; run = $3 + 0; passed = failed = skipped = 0; cancelled = 0 }
        kind == "node" && /^(ℹ|#) pass [0-9]+$/ { passed = $3 + 0 }
        kind == "node" && /^(ℹ|#) fail [0-9]+$/ { failed = $3 + 0 }
        kind == "node" && /^(ℹ|#) cancelled [0-9]+$/ { cancelled = $3 + 0 }
        kind == "node" && /^(ℹ|#) skipped [0-9]+$/ { skipped += $3 + 0 }
        kind == "node" && /^(ℹ|#) todo [0-9]+$/ { skipped += $3 + 0 }
        END { if (found) print run "\t" passed "\t" failed + cancelled "\t" skipped "\t" names }
    ' | jq -R -s -c --arg gate "$2" '
        split("\n") | map(select(length > 0) | split("\t")) | map(
            {run: (.[0]|tonumber), passed: (.[1]|tonumber), failed: (.[2]|tonumber),
             skipped: (.[3]|tonumber), flaky: 0, slow: 0, doctests: null, flaky_tests: [],
             failed_tests: (.[4] // "" | if . == "" then [] else split("|") end),
             label: "suite", suite: ({agentic: "agentic", mcpjam: "vitest", worker: "node test"}[$gate])})'
}

# name_modes <gate> <passes-json>: gives each pass its mode. `just test` runs the
# store modes same, then separate, so two nextest passes of the test gate are named
# that way; any other pass is "pass N" (nextest) or keeps "cargo test".
name_modes() {
    jq -c --arg gate "$1" '
        (map(select(.label == "nextest")) | length) as $n
        | to_entries | map(
            .key as $i | .value
            | .mode = (if .label == "suite" then .suite
                       elif .label == "cargo test" then "cargo test"
                       elif $gate == "test" and $n == 2 then (["same", "separate"][$i])
                       else "pass \($i + 1)" end)
            | del(.label, .suite))' <<<"$2"
}

# tree_state: the checkout's state as one JSON object {head, dirty, tree}. `tree` is "" for a
# clean tree, else a sha256 of the status, the diff against HEAD and the untracked files'
# contents (a symlink by its target), so a dirty tree that changed is told from one that did
# not; null when that fingerprint cannot be taken (an untracked name git quotes, an unreadable
# file), while head and dirty are still given. Fails only when git cannot name the worktree,
# HEAD or the status. Every git call is bounded (agentic_git) and takes no optional lock, so
# it never blocks a concurrent commit.
tree_state() {
    local top head status_out tree="" dirty=false
    top=$(agentic_git rev-parse --show-toplevel) || return 1
    head=$(agentic_git rev-parse HEAD) || return 1
    status_out=$(agentic_git --no-optional-locks -C "$top" status --porcelain --untracked-files=all) || return 1
    if [ -n "$status_out" ]; then
        dirty=true
        tree=$(tree_fingerprint "$top" "$status_out") || tree=null
    fi
    jq -n -c --arg head "$head" --argjson dirty "$dirty" --arg tree "$tree" \
        '{head: $head, dirty: $dirty, tree: (if $tree == "null" then null else $tree end)}'
}

# tree_fingerprint <top> <status>: sha256 of a dirty tree (see tree_state); fails when a part of
# it cannot be read.
tree_fingerprint() {
    local top=$1 diff untracked path hashes="" sum
    diff=$(agentic_git --no-optional-locks -C "$top" diff --binary --no-ext-diff HEAD) || return 1
    untracked=$(agentic_git -C "$top" -c core.quotePath=false ls-files --others --exclude-standard) || return 1
    if [ -n "$untracked" ]; then
        local -a files=()
        while IFS= read -r path; do
            # A name git quotes cannot be passed back as a path.
            [ "${path:0:1}" != '"' ] || return 1
            if [ -L "$top/$path" ]; then
                hashes+="link $path -> $(readlink -- "$top/$path")"$'\n'
            else
                files+=("$path")
            fi
        done <<<"$untracked"
        if [ "${#files[@]}" -gt 0 ]; then
            hashes+=$(agentic_git -C "$top" hash-object -- "${files[@]}") || return 1
        fi
    fi
    sum=$(printf '%s\n%s\n%s\n' "$2" "$diff" "$hashes" | sha256sum) || return 1
    printf '%s\n' "${sum%% *}"
}

# env_json: head and dirty flag (from the start state in AGENTIC_RECORD_START when it is one,
# see "Head and tree during the run" above), the state at the end, and the environment that
# steers the tests.
env_json() {
    local end
    end=$(tree_state) || return 1
    local rustc cargo nextest
    rustc=$(agentic_bounded_call rustc --version 2>/dev/null | head -n 1) || rustc=""
    cargo=$(agentic_bounded_call cargo --version 2>/dev/null | head -n 1) || cargo=""
    nextest=$(agentic_bounded_call cargo nextest --version 2>/dev/null | head -n 1) || nextest=""
    jq -n -c --argjson end "$end" --arg start "${AGENTIC_RECORD_START-}" \
        --arg threads "${NEXTEST_TEST_THREADS-}" --argjson threads_set "$([ -n "${NEXTEST_TEST_THREADS+x}" ] && echo true || echo false)" \
        --arg store "${OKF_TEST_STORE-}" --argjson store_set "$([ -n "${OKF_TEST_STORE+x}" ] && echo true || echo false)" \
        --arg rustc "$rustc" --arg cargo "$cargo" --arg nextest "$nextest" \
        --arg build_toolchain "${AGENTIC_RECORD_TOOLCHAIN-}" '
        ($start | try fromjson catch null
         | if type == "object" and (.head | type) == "string" and (.dirty | type) == "boolean"
              and ((.tree | type) == "string" or .tree == null) then . else null end) as $s
        | {head: ($s // $end).head, dirty: ($s // $end).dirty,
         head_at_end: $end.head, dirty_at_end: $end.dirty,
         # Known changed when HEAD or the dirty flag differ; unknown when either fingerprint is.
         changed_during_run: (if $s == null then null
                              elif $s.head != $end.head or $s.dirty != $end.dirty then true
                              elif $s.tree == null or $end.tree == null then null
                              else $s.tree != $end.tree end),
         env: {NEXTEST_TEST_THREADS: (if $threads_set then $threads else null end),
               OKF_TEST_STORE: (if $store_set then $store else null end),
               rustc: (if $rustc == "" then "unknown" else $rustc end),
               cargo: (if $cargo == "" then "unknown" else $cargo end),
               nextest: (if $nextest == "" then "unknown" else $nextest end),
               build_toolchain: (if $build_toolchain == "" then null else $build_toolchain end)}}'
}

iso() { date -u -d "@$1" +%Y-%m-%dT%H:%M:%SZ; }

# append_line <json>: appends one record to the file of the record's head; prints the file's path.
append_line() {
    local file
    file=$(record_file "$(jq -r .head <<<"$1")") || return 1
    printf '%s\n' "$1" >>"$file" || return 1
    printf '%s\n' "$file"
}

# warn_unvalidated <record> <who>: a warning on stderr when the record cannot validate its head.
warn_unvalidated() {
    jq -r --arg who "$2" '
        if .changed_during_run == true then
            "\($who): warning: HEAD or the tree changed while the gate ran (head \(.head[0:12])"
            + "\(if .dirty then " dirty" else "" end) at the start, \(.head_at_end[0:12])"
            + "\(if .dirty_at_end then " dirty" else "" end) at the end); this record validates neither head"
        elif .changed_during_run == null then
            "\($who): warning: the tree state at the start or the end could not be read; this record does not validate head \(.head[0:12])"
        else empty end' <<<"$1" >&2
}

cmd_gate() {
    local gate=$1 exit_code=$2 start=$3 end=$4 log=$5 passes='[]' base record file
    shift 5
    # A gate whose output was meant to be kept (a log other than -) but that cannot be read or
    # parsed has passes null (counts unknown), never [] (no counts).
    if [ "$log" != - ]; then
        if [ -r "$log" ] && passes=$(parse_counts "$log" "$gate") && passes=$(name_modes "$gate" "$passes"); then
            :
        else
            passes=null
            [ -r "$log" ] || log=-
        fi
    fi
    base=$(env_json) || return 1
    record=$(jq -c -n --argjson base "$base" --arg gate "$gate" --argjson exit "$exit_code" \
        --arg start "$(iso "$start")" --arg end "$(iso "$end")" --argjson seconds "$((end - start))" \
        --argjson passes "$passes" --arg log "$([ "$log" = - ] && echo "" || echo "$log")" \
        --arg skipped "${AGENTIC_RECORD_SKIPPED:-}" \
        --args '$base + {kind: "gate", gate: $gate, args: $ARGS.positional, exit: $exit, start: $start,
                         end: $end, seconds: $seconds, passes: $passes,
                         log: (if $log == "" then null else $log end),
                         skipped: (if $skipped == "" then null else $skipped end)}' -- "$@")
    file=$(append_line "$record") || return 1
    # The record is written: what follows only reports it, and never fails the writer.
    summary_line "$record" "$file" >&2 || true
    warn_unvalidated "$record" gate.sh || true
    jq -r '(.passes // [])[] | .flaky_tests[]' <<<"$record" | while IFS= read -r name; do
        echo "gate.sh: FLAKY $name" >&2
    done || true
}

# summary_line <record> <file>: the one line printed per gate run.
summary_line() {
    jq -r --arg file "$2" '
        "gate.sh: record: \(.gate) head \(.head[0:12])\(if .dirty then " (dirty tree)" else "" end)"
        + (if .changed_during_run == true then " (changed during run)"
           elif .changed_during_run == null then " (unvalidated: tree state unknown)" else "" end)
        + " exit \(.exit)"
        + (if .skipped != null then ", skipped (\(.skipped))"
           elif .passes == null then ", test counts unreadable"
           elif (.passes | length) == 0 then ", no test counts"
           else ", " + (.passes | map("\(.mode) \(.run) run \(.passed) passed \(.failed) failed \(.skipped) skipped \(.flaky) flaky") | join("; ")) end)
        + " -> \($file)"' <<<"$1"
}

cmd_append() {
    local body base record
    body=$(cat)
    jq -e 'type == "object"' >/dev/null <<<"$body" || { echo "gate-record.sh: append wants a JSON object on stdin" >&2; return 2; }
    base=$(env_json) || return 1
    record=$(jq -c -n --argjson base "$base" --argjson body "$body" '$base + $body')
    append_line "$record" >/dev/null || return 1
    warn_unvalidated "$record" gate-check.sh || true
}

sub=${1:-}
[ -n "$sub" ] || { echo "usage: gate-record.sh file|state|parse|gate|append ..." >&2; exit 2; }
shift
case "$sub" in
    file) [ $# -le 1 ] || { echo "usage: gate-record.sh file [head]" >&2; exit 2; }
          record_file "${1:-}" ;;
    state) tree_state ;;
    parse) { [ $# = 1 ] || [ $# = 2 ]; } || { echo "usage: gate-record.sh parse <log> [gate]" >&2; exit 2; }
           name_modes "${2:-}" "$(parse_counts "$1" "${2:-}")" ;;
    gate) [ $# -ge 5 ] || { echo "usage: gate-record.sh gate <gate> <exit> <start> <end> <log|-> [arg...]" >&2; exit 2; }
          cmd_gate "$@" ;;
    append) cmd_append ;;
    *) echo "gate-record.sh: unknown subcommand '$sub'" >&2; exit 2 ;;
esac
