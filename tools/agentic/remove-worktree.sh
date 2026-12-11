#!/usr/bin/env bash
# remove-worktree.sh <worktree> [--branch] [--force-branch] [--base <ref>]
#
# Removes a worktree after its PR has merged, and frees its Cargo build output,
# which `git worktree remove` leaves behind: with `build-dir` set outside the
# checkout, each worktree builds into its own hashed directory, and a worktree
# can leave tens of GiB there. Refuses (exit 1, nothing changed) unless:
#   1. the path is a registered worktree of this repository, not the main
#      checkout;
#   2. no process has its working directory inside it (a clean would break a
#      running build or test; the same /proc check watchdog.sh uses);
#   3. with --branch, the worktree's branch is merged into the base: --base
#      <ref> (for example origin/milestone/<epic>-<slug>, for a PR merged into a
#      milestone branch), else $AGENTIC_BASE_REF, else origin/main; unless
#      --force-branch is also given.
# Before the clean, gate records that name a flaky test are kept (#1538): see
# keep_gate_records below. A failure to keep warns and never blocks the removal.
# Then, in order: `cargo clean` in the worktree when it has a Cargo.toml,
# bounded by $AGENTIC_CLEAN_TIMEOUT (default 600 s); a failed or timed-out
# clean stops here and keeps the worktree. Then `git worktree remove` (never
# forced, so uncommitted work keeps the worktree), then with --branch or
# --force-branch `git branch -D`. Prints one REMOVED line.
# Every git and cargo call is bounded.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source-path=SCRIPTDIR source=lib.sh
source "$here/lib.sh"

usage="usage: remove-worktree.sh <worktree> [--branch] [--force-branch] [--base <ref>]"
target=""
delete_branch=0
force_branch=0
base=${AGENTIC_BASE_REF:-origin/main}
while [ $# -gt 0 ]; do
    case "$1" in
        --branch) delete_branch=1 ;;
        --force-branch) delete_branch=1 force_branch=1 ;;
        --base)
            [ $# -ge 2 ] && [ -n "$2" ] || { echo "$usage" >&2; exit 2; }
            base=$2; shift ;;
        -*) echo "$usage" >&2; exit 2 ;;
        *) [ -z "$target" ] || { echo "$usage" >&2; exit 2; }; target=$1 ;;
    esac
    shift
done
[ -n "$target" ] || { echo "$usage" >&2; exit 2; }

refuse() { echo "REFUSE: $*"; exit 1; }

main=$(agentic_main_checkout) || refuse "could not find the main checkout"
[ -d "$target" ] || refuse "$target is not a directory"
wt=$(cd "$target" && pwd -P)
[ "$wt" != "$main" ] || refuse "$wt is the main checkout"

# The registered worktrees: "worktree <path>", then "branch refs/heads/<name>"
# (absent when detached), one blank-line-separated record each.
listing=$(agentic_git -C "$main" worktree list --porcelain) \
    || refuse "could not list the worktrees"
registered=0
branch=""
while read -r key value; do
    case "$key" in
        worktree)
            [ "$registered" = 0 ] || break # the next record: ours is complete
            [ "$value" != "$wt" ] || registered=1
            ;;
        branch) [ "$registered" = 1 ] && branch=${value#refs/heads/} ;;
    esac
done <<<"$listing"
[ "$registered" = 1 ] || refuse "$wt is not a registered worktree of this repository"

busy=$(agentic_procs_inside "$wt")
[ -z "$busy" ] || refuse "processes are running inside $wt (pid, cwd, name):"$'\n'"$busy"

if [ "$delete_branch" = 1 ]; then
    [ -n "$branch" ] || refuse "$wt has no branch (detached HEAD) to delete"
    if [ "$force_branch" = 0 ]; then
        merged=0
        agentic_git -C "$main" merge-base --is-ancestor "refs/heads/$branch" "$base" && merged=1
        [ "$merged" = 1 ] \
            || refuse "branch $branch is not merged into $base (use --force-branch to delete it anyway)"
    fi
fi

# keep_gate_records: copies the gate records that name a flaky test, with the logs
# they point at, to <git-common-dir>/gate-records/<branch>/ (#1538), so a flake's
# failing output outlives `cargo clean`. Without it the only copy of a flaky
# test's first-try output is deleted with target/ minutes after the merge.
#   - A record file is kept when some gate record has a non-empty flaky_tests in
#     a pass, or a repeat record has both a passing and a failing iteration (no
#     log). Failed-only records are not kept: a gate that failed and was fixed is
#     routine, and a mutation check (kind mutation, outcome failed_as_expected)
#     fails on purpose, through ordinary gate records that look the same.
#   - Every gate record's log in a kept file is copied (a repeat run's failing
#     iteration is not flaky itself, but its output is why the file is kept).
#   - A log over $AGENTIC_KEEP_LOG_MIB (default 8) is kept as its last that many MiB.
#   - Files older than $AGENTIC_KEEP_DAYS (default 90) are pruned; then the oldest
#     files are deleted until the directory is within $AGENTIC_KEEP_MAX_MIB
#     (default 64), never one kept by this run.
#   - Everything is private to the user (umask 077), inside the repository's own .git.
# Prints one KEPT line when something was kept. Returns 1 on any failure; the
# caller warns and carries on.
keep_gate_records() (
    umask 077
    local src=${AGENTIC_RECORD_DIR:-$wt/target/gate-records} common root dest name
    local log_cap=$((${AGENTIC_KEEP_LOG_MIB:-8} * 1048576))
    local total_cap=$((${AGENTIC_KEEP_MAX_MIB:-64} * 1048576))
    local flaky='.kind == "gate" and ((.passes // []) | any(.flaky_tests | length > 0))'
    local repeat='.kind == "repeat" and .passed > 0 and .failed > 0'
    local file logfile dest_log size total n_files=0 n_logs=0 bytes=0 mtime path
    local -a kept=()
    [ -d "$src" ] || return 0
    command -v jq >/dev/null || return 1
    common=$(agentic_git -C "$main" rev-parse --path-format=absolute --git-common-dir) || return 1
    root=$common/gate-records
    name=${branch:-$(basename "$wt")}
    dest=$root/${name//\//-}
    mkdir -p "$dest" || return 1
    chmod 700 "$root" "$dest" || return 1 # a directory made earlier, with a wider mode
    for file in "$src"/*.jsonl; do
        [ -f "$file" ] || continue
        jq -e -s "any(.[]; $flaky or $repeat)" "$file" >/dev/null 2>&1 || continue
        cp -- "$file" "$dest/" || return 1
        kept+=("$dest/$(basename "$file")"); n_files=$((n_files + 1))
        while IFS= read -r logfile; do
            [ -n "$logfile" ] && [ -f "$src/$(basename "$logfile")" ] || continue
            dest_log=$dest/$(basename "$logfile")
            if [ "$(stat -c %s -- "$src/$(basename "$logfile")")" -gt "$log_cap" ]; then
                echo "warning: $(basename "$logfile") is over ${AGENTIC_KEEP_LOG_MIB:-8} MiB; keeping its tail" >&2
                tail -c "$log_cap" -- "$src/$(basename "$logfile")" >"$dest_log" || return 1
            else
                cp -- "$src/$(basename "$logfile")" "$dest_log" || return 1
            fi
            kept+=("$dest_log"); n_logs=$((n_logs + 1))
        done < <(jq -r 'select(.kind == "gate") | .log // empty' "$file")
    done
    # Prune by age, then by total size (oldest first, never this run's files).
    find "$root" -type f -mtime "+${AGENTIC_KEEP_DAYS:-90}" -delete || return 1
    total=$(find "$root" -type f -printf '%s\n' | awk '{s += $1} END {print s + 0}') || return 1
    while [ "$total" -gt "$total_cap" ]; do
        path=""
        while read -r mtime size path; do
            case " ${kept[*]:-} " in *" $path "*) path=""; continue ;; esac
            break
        done < <(find "$root" -type f -printf '%T@ %s %p\n' | sort -n)
        [ -n "$path" ] || break
        rm -f -- "$path" && total=$((total - size)) || return 1
    done
    find "$root" -mindepth 1 -type d -empty -delete || return 1
    for path in "${kept[@]:-}"; do
        [ -f "$path" ] && bytes=$((bytes + $(stat -c %s -- "$path")))
    done
    [ "$n_files" = 0 ] || echo "KEPT gate records: $n_files file(s), $n_logs log(s), $((bytes / 1024)) KiB -> $dest"
    return 0
)

# clean_build_output_steps: the bounded `cargo clean` of the worktree, between
# agentic_cap_begin and agentic_cap_finish, so its log follows lib.sh's
# "Signals" invariant (#1193): an INT or TERM during the clean (which
# agentic_run_bounded passes on to the capture's recording traps) leaves no
# log behind, and nothing runs or prints after it. Sets cleaned. Returns 1,
# with a REFUSE line printed, when the clean failed or timed out.
clean_build_output_steps() {
    local log clean_status=0 why summary
    agentic_cap_mktemp log "${TMPDIR:-/tmp}/remove-worktree.XXXXXX" || {
        agentic_cap_live && echo "REFUSE: could not create a temp file for the cargo clean output"
        return 1
    }
    agentic_cap_live || return
    # cargo runs inside the worktree so its config and build dir resolve there.
    # shellcheck disable=SC2016 # $1 is for the inner bash, not this shell
    agentic_run_bounded "${AGENTIC_CLEAN_TIMEOUT:-600}" \
        bash -c 'cd "$1" && exec cargo clean' _ "$wt" >"$log" 2>&1 || clean_status=$?
    agentic_cap_live || return
    if [ "$clean_status" != 0 ]; then
        why="failed (exit $clean_status)"
        [ "$agentic_timed_out" = 1 ] && why="timed out after ${AGENTIC_CLEAN_TIMEOUT:-600} s"
        agentic_cap_live || return
        echo "REFUSE: cargo clean $why in $wt; the worktree is kept. Output:"
        agentic_cap_live || return
        tail -n 20 "$log"
        return 1
    fi
    agentic_cap_live || return
    summary=$(sed -n 's/^.*Removed \(.*\)$/\1/p' "$log" | tail -n 1)
    cleaned="cargo clean: removed ${summary:-nothing reported}"
}

keep_gate_records || echo "warning: could not keep the gate records of $wt; removal continues" >&2

cleaned="no Cargo.toml, cargo clean skipped"
if [ -f "$wt/Cargo.toml" ]; then
    clean_status=0
    agentic_cap_begin
    clean_build_output_steps || clean_status=$?
    # A recorded signal is re-raised here, after the log is removed.
    agentic_cap_finish "$clean_status" || exit 1
fi

agentic_git -C "$main" worktree remove "$wt" \
    || refuse "git could not remove $wt (uncommitted changes? the build output is already cleaned)"
extra=""
if [ "$delete_branch" = 1 ]; then
    agentic_git -C "$main" branch -D "$branch" >/dev/null \
        || refuse "removed $wt, but could not delete branch $branch"
    extra="; deleted branch $branch"
fi
echo "REMOVED $wt ($cleaned)$extra"
