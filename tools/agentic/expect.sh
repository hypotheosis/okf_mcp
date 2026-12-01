#!/usr/bin/env bash
# expect.sh start <worktree> [label] | done <worktree> | list
#
# Coordinator-side ledger of reports the coordinator is waiting for (#850).
# `start` records that an agent in <worktree> owes a report: run it when you
# start the agent and again whenever you send it back (review comments). `done`
# clears it when the report arrives. watchdog.sh exits 3 when a pending
# expectation's worktree has gone idle, so an agent that stopped without a
# report does not leave the coordinator waiting for hours.
# The ledger is one file per worktree, named by the worktree's basename, under
# <git-common-dir>/agentic-expect/, shared by every worktree. Each holds
# `start=<epoch>`, `path=<worktree>` and `label=<one line>`. `start` again on
# the same worktree replaces the entry and restarts its quiet clock.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

usage() { echo "usage: expect.sh start <worktree> [label] | done <worktree> | list" >&2; exit 2; }

# The absolute, symlink-free path of a worktree directory, or exit 2.
resolve() {
    [ -d "${1:-}" ] || { echo "expect.sh: no such directory: ${1:-}" >&2; exit 2; }
    (cd "$1" && pwd -P)
}

# write_expectation <worktree> <label>: writes the ledger entry through a temp
# file in the ledger directory, between agentic_cap_begin and agentic_cap_finish
# (lib.sh, "Signals"). The temp file is registered by the statement that creates
# it, so an INT or TERM or a failed write leaves nothing behind (#1267). After
# the mv the registered name no longer exists, so the exit's removal is a no-op
# and the entry stays. Returns 1 when a step fails or a signal is recorded.
write_expectation() {
    local tmp
    agentic_cap_mktemp tmp "$dir/.new.XXXXXX" || return 1
    agentic_cap_live || return 1
    printf 'start=%s\npath=%s\nlabel=%s\n' "$(agentic_now)" "$1" "$2" >"$tmp" || return 1
    agentic_cap_live || return 1
    mv "$tmp" "$dir/$(basename "$1")"
}

command=${1:-}
dir=$(agentic_expect_dir)
case "$command" in
    start)
        wt=$(resolve "${2:-}")
        # One line, no control characters, so the file stays parseable.
        label=$(printf '%s' "${3:-}" | tr -d '\000-\037')
        mkdir -p "$dir"
        start_status=0
        agentic_cap_begin
        write_expectation "$wt" "$label" || start_status=$?
        # The exit removes the temp file if the mv never happened (a failed
        # write, a signal) and re-raises a recorded INT or TERM (#1267).
        agentic_cap_finish "$start_status" || exit $?
        echo "expecting a report from $(basename "$wt")"
        ;;
    done)
        wt=$(resolve "${2:-}")
        if rm -f "$dir/$(basename "$wt")"; then
            echo "cleared the expectation for $(basename "$wt")"
        fi
        ;;
    list)
        now=$(agentic_now)
        for file in "$dir"/*; do
            [ -f "$file" ] || continue
            started=$(agentic_expect_field "$file" start)
            case "$started" in '' | *[!0-9]*) started=$now ;; esac
            echo "$(basename "$file") waiting $((now - started))s: $(agentic_expect_field "$file" label)"
        done
        ;;
    *) usage ;;
esac
