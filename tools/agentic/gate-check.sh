#!/usr/bin/env bash
# gate-check.sh repeat <N> <gate> [gate args...]
# gate-check.sh mutate (--patch <file> | --revert <file> [--to <ref>]) <gate> [gate args...]
#
# Recorded forms of the two checks a PR's Validation section usually retypes by
# hand (#1397). Each runs gate.sh (so every run also has its own gate record) and
# then appends one more record, with the head SHA, to the same
# target/gate-records/<head12>.jsonl (see gate-record.sh).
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
#                      from HEAD
#   It then checks the tree is clean again. The record (kind "mutation") has the
#   mutation, the gate and its arguments, the observed exit code, the outcome and
#   whether the tree was restored. Exit 0 when the gate failed as expected
#   (outcome "failed_as_expected"), 1 when it passed ("unexpected_pass": the
#   check proves nothing), 3 on a timeout ("hang"), 4 when the tree could not be
#   restored (the record says so; fix the tree by hand), 2 when the mutation could
#   not be applied or the tree was not clean (nothing ran, nothing recorded).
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

# record <json>: appends the check's own record.
record() {
    "$here/gate-record.sh" append <<<"$1" || echo "gate-check.sh: warning: could not write the record" >&2
}

now_iso() { date -u +%Y-%m-%dT%H:%M:%SZ; }

cmd_repeat() {
    [ $# -ge 2 ] || usage
    local n=$1 gate=$2 i rc started outcomes='[]' worst=0
    shift 2
    [[ "$n" =~ ^[0-9]+$ ]] && [ "$n" -ge 1 ] && [ "$n" -le 50 ] \
        || { echo "gate-check.sh: N must be 1 to 50, not '$n'" >&2; exit 2; }
    started=$(now_iso)
    for ((i = 1; i <= n; i++)); do
        rc=0
        "$here/gate.sh" "$gate" "$@" || rc=$?
        outcomes=$(jq -c --argjson i "$i" --argjson rc "$rc" '. + [{iteration: $i, exit: $rc}]' <<<"$outcomes")
        if [ "$rc" = 124 ]; then worst=3; elif [ "$rc" != 0 ] && [ "$worst" = 0 ]; then worst=1; fi
    done
    record "$(jq -n -c --arg gate "$gate" --argjson n "$n" --arg start "$started" --arg end "$(now_iso)" \
        --argjson outcomes "$outcomes" --args '
        {kind: "repeat", gate: $gate, args: $ARGS.positional, n: $n, start: $start, end: $end,
         iterations: $outcomes,
         passed: ($outcomes | map(select(.exit == 0)) | length),
         failed: ($outcomes | map(select(.exit != 0)) | length)}' -- "$@")"
    echo "gate-check.sh: repeat $gate x$n: $(jq -r 'map(.exit | tostring) | join(" ")' <<<"$outcomes") (exit codes)" >&2
    exit "$worst"
}

mutation_kind="" mutation_target="" mutation_ref="" mutation_applied=0

# restore_tree: undoes the mutation; succeeds when the tree is clean afterwards.
restore_tree() {
    local out
    if [ "$mutation_applied" = 1 ]; then
        case "$mutation_kind" in
            # --check first: when the signal came before the patch applied, there is nothing to undo.
            patch) ! git apply -R --check -- "$mutation_target" 2>/dev/null \
                       || git apply -R -- "$mutation_target" 2>/dev/null || true ;;
            revert) git restore --source=HEAD --worktree -- "$mutation_target" 2>/dev/null || true ;;
        esac
        mutation_applied=0
    fi
    out=$(git status --porcelain) || return 1
    [ -z "$out" ]
}

cmd_mutate() {
    local gate rc=0 started restored=true outcome code record_target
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
    if [ -n "$(git status --porcelain)" ]; then
        echo "gate-check.sh: the tree is not clean; commit or set aside your changes first (nothing ran)" >&2
        exit 2
    fi
    # Own the cleanup before the first side effect (#1523). A signal that arrives while
    # git changes the tree is handled by bash only once that git command has finished, so
    # `exit` runs the EXIT trap after the mutation is complete, and restore_tree undoes it.
    # mutation_applied is set before the change, and restore_tree is safe to run when the
    # change never happened (a revert is idempotent; a patch is reversed only if it is applied).
    trap 'restore_tree || true' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    if [ "$mutation_kind" = patch ]; then
        # The patch is read before the tree changes; a relative path is relative to here.
        mutation_target=$(realpath -- "$mutation_target")
        git apply --check -- "$mutation_target" || { echo "gate-check.sh: the patch does not apply (nothing ran)" >&2; exit 2; }
        mutation_applied=1
        git apply -- "$mutation_target"
    else
        [ -n "$mutation_ref" ] || mutation_ref=$(git merge-base HEAD origin/main) \
            || { echo "gate-check.sh: no merge base with origin/main; pass --to <ref> (nothing ran)" >&2; exit 2; }
        mutation_ref=$(git rev-parse --verify --end-of-options "$mutation_ref^{commit}") \
            || { echo "gate-check.sh: unknown ref (nothing ran)" >&2; exit 2; }
        mutation_applied=1
        git restore --source="$mutation_ref" --worktree -- "$mutation_target" \
            || { echo "gate-check.sh: cannot revert '$mutation_target' to $mutation_ref (nothing ran)" >&2; exit 2; }
    fi
    # The record names a patch by its file name only, so no absolute path lands in it.
    record_target=$mutation_target
    [ "$mutation_kind" != patch ] || record_target=$(basename -- "$mutation_target")
    started=$(now_iso)
    "$here/gate.sh" "$gate" "$@" || rc=$?
    restore_tree || restored=false
    trap - EXIT INT TERM
    case "$rc" in
        0) outcome=unexpected_pass; code=1 ;;
        124) outcome=hang; code=3 ;;
        *) outcome=failed_as_expected; code=0 ;;
    esac
    [ "$restored" = true ] || code=4
    record "$(jq -n -c --arg kind "$mutation_kind" --arg target "$record_target" --arg ref "$mutation_ref" \
        --arg gate "$gate" --argjson rc "$rc" --arg outcome "$outcome" --argjson restored "$restored" \
        --arg start "$started" --arg end "$(now_iso)" --args '
        {kind: "mutation",
         mutation: ({type: $kind, target: $target}
                    + (if $ref == "" then {} else {from: $ref} end)),
         gate: $gate, args: $ARGS.positional, exit: $rc, outcome: $outcome,
         restored: $restored, start: $start, end: $end}' -- "$@")"
    echo "gate-check.sh: $mutation_kind check on $gate: exit $rc, $outcome, tree restored: $restored" >&2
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
