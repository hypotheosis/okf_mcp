#!/usr/bin/env bash
# gate-check.sh repeat <N> <gate> [gate args...]
# gate-check.sh mutate (--patch <file> | --revert <file> [--to <ref>]) <gate> [gate args...]
#
# Recorded forms of the two checks a PR's Validation section usually retypes by
# hand (#1397). Each runs gate.sh (so every run also has its own gate record; always
# with AGENTIC_DOCS_SKIP=0, so a docs-only change never turns a check into a skip) and
# then appends one more record, with the head SHA, to the same
# target/gate-records/<head12>.jsonl (see gate-record.sh). The checkout's state is
# taken before the check changes or runs anything: the record's head and dirty flag
# are that state, and changed_during_run says whether HEAD or the tree (beyond a
# mutation that was restored) changed by the end; such a record validates no head.
#
# repeat: runs the gate N times (1 to 50), one after the other (plain repeats,
#   never in parallel or under stress), and keeps going after a failure. The record
#   (kind "repeat") has every iteration's exit code. Exit 0 when every iteration
#   exited 0, 1 when any failed, 3 when any hit the gate's time limit (124).
#
# mutate: the check "this test fails without the fix". It needs a clean tree (no
#   tracked change and no untracked file that git does not ignore), applies the
#   mutation, runs the gate, and restores the tree on every exit, signals included:
#     --patch <file>   git apply <file>; undone with git apply -R
#     --revert <file>  puts <file> back as it was at <ref> (--to, default the merge
#                      base with origin/main), without touching the index; restored
#                      from HEAD, and a file the revert created (at <ref>, deleted by
#                      HEAD) is removed with any directory made for it. Refused
#                      (exit 2) when such a file already exists, ignored by git
#   It then checks the tree is clean again. The record (kind "mutation") has the
#   mutation, the gate and its arguments, the observed exit code, the outcome and
#   whether the tree was restored. Exit 0 when the gate failed as expected
#   (outcome "failed_as_expected"; for a gate with test counts (test, test-ui, narrow,
#   agentic, mcpjam, worker) only when its record shows at least one failed test, #1532:
#   the record's tests_failed), 1 when it passed ("unexpected_pass": the
#   check proves nothing), 3 on a timeout ("hang"), 5 when the gate exited 2, 126,
#   127, 130 or 143 (outcome "invalid": a usage error, a missing command or an interrupted
#   gate says nothing about the code, and for a gate with test counts also a nonzero exit
#   with no failed test in its record: a mutation that does not compile exits 101 before any
#   test runs; a record with no counts, unreadable counts or failed 0 is not evidence either;
#   fmt, lint, dylint, release and build-release have no counts, so their exit code decides), 4 when the tree could not be restored (the record
#   says so; fix the tree by hand), 2 when the gate is unknown, the mutation could not be
#   applied, git could not read the tree or the tree was not clean (nothing ran, nothing
#   recorded). Every git call is bounded (AGENTIC_CALL_TIMEOUT).
#
# The gate arguments are gate.sh's: `gate-check.sh mutate --revert src/x.rs narrow
# --lib -- some_test` runs `gate.sh narrow --lib -- some_test` on the mutated tree.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

usage() {
    echo "usage: gate-check.sh repeat <N> <gate> [args...]" >&2
    echo "       gate-check.sh mutate (--patch <file> | --revert <file> [--to <ref>]) <gate> [args...]" >&2
    exit 2
}

# record <json> <start-state>: appends the check's own record. <start-state> is the checkout's
# state before the check changed or ran anything (gate-record.sh state), so the record names that
# head and says whether HEAD or the tree changed during the check.
record() {
    AGENTIC_RECORD_START=$2 "$here/gate-record.sh" append <<<"$1" \
        || echo "gate-check.sh: warning: could not write the record" >&2
}

now_iso() { date -u +%Y-%m-%dT%H:%M:%SZ; }

cmd_repeat() {
    [ $# -ge 2 ] || usage
    local n=$1 gate=$2 i rc started outcomes='[]' worst=0 state
    shift 2
    [[ "$n" =~ ^[0-9]+$ ]] && [ "$n" -ge 1 ] && [ "$n" -le 50 ] \
        || { echo "gate-check.sh: N must be 1 to 50, not '$n'" >&2; exit 2; }
    valid_gate "$gate" || { echo "gate-check.sh: '$gate' is not a gate gate.sh knows (nothing ran)" >&2; exit 2; }
    state=$("$here/gate-record.sh" state 2>/dev/null) || state=unknown
    started=$(now_iso)
    for ((i = 1; i <= n; i++)); do
        rc=0
        AGENTIC_DOCS_SKIP=0 "$here/gate.sh" "$gate" "$@" || rc=$?
        outcomes=$(jq -c --argjson i "$i" --argjson rc "$rc" '. + [{iteration: $i, exit: $rc}]' <<<"$outcomes")
        if [ "$rc" = 124 ]; then worst=3; elif [ "$rc" != 0 ] && [ "$worst" = 0 ]; then worst=1; fi
    done
    record "$(jq -n -c --arg gate "$gate" --argjson n "$n" --arg start "$started" --arg end "$(now_iso)" \
        --argjson outcomes "$outcomes" --args '
        {kind: "repeat", gate: $gate, args: $ARGS.positional, n: $n, start: $start, end: $end,
         iterations: $outcomes,
         passed: ($outcomes | map(select(.exit == 0)) | length),
         failed: ($outcomes | map(select(.exit != 0)) | length)}' -- "$@")" "$state"
    echo "gate-check.sh: repeat $gate x$n: $(jq -r 'map(.exit | tostring) | join(" ")' <<<"$outcomes") (exit codes)" >&2
    exit "$worst"
}

mutation_kind="" mutation_target="" mutation_ref="" mutation_applied=0
# A revert can create files: those under the target at <ref> but not in HEAD (HEAD deleted
# them). They are not in the index, so a restore from HEAD leaves them; restore_tree removes
# them, and the directories made for them, by these lists (paths relative to mutation_top).
mutation_top="" mutation_created=() mutation_new_dirs=()

# plan_revert: fills mutation_created and mutation_new_dirs before the revert runs. Fails (and
# nothing has changed) when git cannot list the paths, a name needs quoting, or a file the revert
# would create already exists (an ignored file the restore would overwrite and not bring back).
plan_revert() {
    local at_ref at_head path dir
    local -A in_head=() new_dir=()
    mutation_top=$(agentic_git rev-parse --show-toplevel) || return 1
    at_ref=$(agentic_git -c core.quotePath=false ls-tree -r --name-only --full-name "$mutation_ref" -- "$mutation_target") || return 1
    at_head=$(agentic_git -c core.quotePath=false ls-tree -r --name-only --full-name HEAD -- "$mutation_target") || return 1
    while IFS= read -r path; do [ -z "$path" ] || in_head[$path]=1; done <<<"$at_head"
    while IFS= read -r path; do
        [ -n "$path" ] && [ -z "${in_head[$path]+x}" ] || continue
        [ "${path:0:1}" != '"' ] || { echo "gate-check.sh: cannot revert a path git quotes: $path" >&2; return 1; }
        if [ -e "$mutation_top/$path" ] || [ -L "$mutation_top/$path" ]; then
            echo "gate-check.sh: the revert would overwrite $path, which HEAD lacks (an ignored file?)" >&2
            return 1
        fi
        mutation_created+=("$path")
        dir=$(dirname -- "$path")
        while [ "$dir" != . ] && [ ! -d "$mutation_top/$dir" ] && [ -z "${new_dir[$dir]+x}" ]; do
            new_dir[$dir]=1
            mutation_new_dirs+=("$dir")
            dir=$(dirname -- "$dir")
        done
    done <<<"$at_ref"
}

# restore_tree: undoes the mutation; succeeds when the tree is clean afterwards. Every git call
# is bounded and captured (agentic_git, AGENTIC_CALL_TIMEOUT), so a stalled git cannot hang the
# cleanup: it fails the restore, which the record and the exit status (4) report.
restore_tree() {
    local out
    if [ "$mutation_applied" = 1 ]; then
        case "$mutation_kind" in
            # --check first: when the signal came before the patch applied, there is nothing to undo.
            patch) ! agentic_git apply -R --check -- "$mutation_target" >/dev/null 2>&1 \
                       || agentic_git apply -R -- "$mutation_target" >/dev/null 2>&1 || true ;;
            # The restore fails when the target holds only created files (HEAD has none of it).
            revert) agentic_git restore --source=HEAD --worktree -- "$mutation_target" >/dev/null 2>&1 || true
                    local path dir
                    for path in "${mutation_created[@]}"; do rm -f -- "${mutation_top:?}/$path"; done
                    # Deepest first: a child directory sorts after its parent, so walk the list backwards.
                    while IFS= read -r dir; do
                        [ -z "$dir" ] || rmdir -- "$mutation_top/$dir" 2>/dev/null || true
                    done < <(printf '%s\n' "${mutation_new_dirs[@]}" | sort -r) ;;
        esac
        mutation_applied=0
    fi
    out=$(agentic_git status --porcelain) || return 1
    [ -z "$out" ]
}

# valid_gate <gate>: gate.sh knows the gate (it exits 2 for a name it does not). Checked before
# anything changes, so a misspelt gate is never run, mutated for, or recorded as a result.
valid_gate() {
    "$here/gate.sh" --known "$1" 2>/dev/null
}

# gate_pid: the gate.sh a mutate check is waiting on, so a signal can stop it at once (bash would
# otherwise run the trap only when a foreground gate.sh, up to 75 minutes, ended).
gate_pid=""
# shellcheck disable=SC2329 # run by the INT and TERM traps
# on_signal <status>: stop the gate, wait for it, and exit (the EXIT trap restores the tree).
on_signal() {
    if [ -n "$gate_pid" ]; then
        kill -TERM "$gate_pid" 2>/dev/null || true
        wait "$gate_pid" 2>/dev/null || true
    fi
    exit "$1"
}

# counted_gate <gate>: gate.sh keeps and parses this gate's test counts (gate-record.sh parse), so a
# mutation's outcome can rest on them. The other gates (fmt, lint, dylint, release, build-release)
# have no counts: their exit code is the only evidence.
counted_gate() {
    case "$1" in
        test | test-ui | narrow | agentic | mcpjam | worker) return 0 ;;
        *) return 1 ;;
    esac
}

# gate_failed_count <record-file> <lines-before> <gate> <start-state> [gate args...]: prints the
# failed tests (plain and doctests, over every pass) of the gate record this run appended, or null
# when there is none or it has no counts (passes [] or null). Only lines after <lines-before> that
# name this gate, head and args count, so another gate's record in the same file is never taken.
gate_failed_count() {
    local file=$1 before=$2 gate=$3 state=$4
    shift 4
    [ -n "$file" ] && [ -r "$file" ] || { echo null; return; }
    tail -n +"$((before + 1))" -- "$file" 2>/dev/null | jq -c -s --arg gate "$gate" \
        --arg head "$(jq -r .head <<<"$state")" --args '
        [.[] | select(.kind == "gate" and .gate == $gate and .head == $head and .args == $ARGS.positional)]
        | last // null
        | if . == null or (.passes | type) != "array" or (.passes | length) == 0 then null
          else [.passes[] | .failed + (.doctests.failed // 0)] | add end' -- "$@" 2>/dev/null \
        || echo null
}

cmd_mutate() {
    local gate rc=0 started restored=true outcome code record_target tests_failed=null why=""
    local gate_file="" lines_before=0
    while [ $# -gt 0 ]; do
        case "$1" in
            --patch) [ $# -ge 2 ] || usage; mutation_kind="patch"; mutation_target=$2; shift 2 ;;
            --revert) [ $# -ge 2 ] || usage; mutation_kind="revert"; mutation_target=$2; shift 2 ;;
            --to) [ $# -ge 2 ] || usage; mutation_ref=$2; shift 2 ;;
            *) break ;;
        esac
    done
    [ -n "$mutation_kind" ] && [ $# -ge 1 ] || usage
    [ -z "$mutation_ref" ] || [ "$mutation_kind" = revert ] || usage
    gate=$1
    shift
    valid_gate "$gate" || { echo "gate-check.sh: '$gate' is not a gate gate.sh knows (nothing ran)" >&2; exit 2; }
    # The state before anything changes: the clean-tree check, and the record's start state.
    local state
    state=$("$here/gate-record.sh" state) \
        || { echo "gate-check.sh: cannot read the tree state (git failed or timed out; nothing ran)" >&2; exit 2; }
    if [ "$(jq -r .dirty <<<"$state")" != false ]; then
        echo "gate-check.sh: the tree is not clean; commit or set aside your changes first (nothing ran)" >&2
        exit 2
    fi
    # Own the cleanup before the first side effect (#1523). Each git call below is a bounded
    # captured call (agentic_git), which records a signal that lands during it and re-raises it
    # when the call ends, so `on_signal` runs the moment the change is complete or stopped, and
    # the EXIT trap's restore_tree undoes it. mutation_applied is set before the change, and
    # restore_tree is safe when the change never happened (a revert is idempotent; a patch is
    # reversed only if the reverse applies).
    trap 'restore_tree || true' EXIT
    trap 'on_signal 130' INT
    trap 'on_signal 143' TERM
    if [ "$mutation_kind" = patch ]; then
        # The patch is read before the tree changes; a relative path is relative to here.
        mutation_target=$(realpath -- "$mutation_target")
        agentic_git apply --check -- "$mutation_target" >/dev/null || { echo "gate-check.sh: the patch does not apply (nothing ran)" >&2; exit 2; }
        mutation_applied=1
        agentic_git apply -- "$mutation_target" >/dev/null || { echo "gate-check.sh: applying the patch failed (nothing ran)" >&2; exit 2; }
    else
        [ -n "$mutation_ref" ] || mutation_ref=$(agentic_git merge-base HEAD origin/main) \
            || { echo "gate-check.sh: no merge base with origin/main; pass --to <ref> (nothing ran)" >&2; exit 2; }
        mutation_ref=$(agentic_git rev-parse --verify --end-of-options "$mutation_ref^{commit}") \
            || { echo "gate-check.sh: unknown ref (nothing ran)" >&2; exit 2; }
        plan_revert || { echo "gate-check.sh: cannot plan the revert of '$mutation_target' (nothing ran)" >&2; exit 2; }
        mutation_applied=1
        agentic_git restore --source="$mutation_ref" --worktree -- "$mutation_target" >/dev/null \
            || { echo "gate-check.sh: cannot revert '$mutation_target' to $mutation_ref (nothing ran)" >&2; exit 2; }
    fi
    # The record names a patch by its file name only, so no absolute path lands in it.
    record_target=$mutation_target
    [ "$mutation_kind" != patch ] || record_target=$(basename -- "$mutation_target")
    # Where the gate's own record will land, and how many lines it already holds (#1532).
    if gate_file=$("$here/gate-record.sh" file "$(jq -r .head <<<"$state")" 2>/dev/null); then
        [ ! -e "$gate_file" ] || lines_before=$(wc -l <"$gate_file") || lines_before=0
    else
        gate_file=""
    fi
    started=$(now_iso)
    # In the background, so a TERM or INT is handled at once (see on_signal).
    AGENTIC_DOCS_SKIP=0 "$here/gate.sh" "$gate" "$@" &
    gate_pid=$!
    wait "$gate_pid" || rc=$?
    gate_pid=""
    restore_tree || restored=false
    trap - EXIT INT TERM
    case "$rc" in
        0) outcome=unexpected_pass; code=1 ;;
        124) outcome=hang; code=3 ;;
        # gate.sh's own usage error (2), a missing command (126, 127) or an interrupted gate
        # (130, 143) say nothing about the code under test: not evidence of a regression.
        2 | 126 | 127 | 130 | 143) outcome=invalid; code=5 ;;
        *)
            if counted_gate "$gate"; then
                # A test gate: the exit code alone does not say a test failed (a mutation that
                # does not compile exits 101 before any test runs). Count from the gate's record.
                tests_failed=$(gate_failed_count "$gate_file" "$lines_before" "$gate" "$state" "$@")
                if [ "$tests_failed" != null ] && [ "$tests_failed" -ge 1 ]; then
                    outcome=failed_as_expected; code=0
                else
                    outcome=invalid; code=5
                    why=" (exit $rc but no failed test in the gate's record: a build error, a crash or no counts)"
                fi
            else
                outcome=failed_as_expected; code=0
            fi ;;
    esac
    [ "$restored" = true ] || code=4
    record "$(jq -n -c --arg kind "$mutation_kind" --arg target "$record_target" --arg ref "$mutation_ref" \
        --arg gate "$gate" --argjson rc "$rc" --arg outcome "$outcome" --argjson restored "$restored" \
        --argjson tests_failed "$tests_failed" --arg start "$started" --arg end "$(now_iso)" --args '
        {kind: "mutation",
         mutation: ({type: $kind, target: $target}
                    + (if $ref == "" then {} else {from: $ref} end)),
         gate: $gate, args: $ARGS.positional, exit: $rc, outcome: $outcome,
         tests_failed: $tests_failed, restored: $restored, start: $start, end: $end}' -- "$@")" "$state"
    echo "gate-check.sh: $mutation_kind check on $gate: exit $rc, $outcome, tree restored: $restored$why" >&2
    exit "$code"
}

[ $# -ge 1 ] || usage
sub=$1
shift
case "$sub" in
    repeat) cmd_repeat "$@" ;;
    mutate) cmd_mutate "$@" ;;
    *) usage ;;
esac
