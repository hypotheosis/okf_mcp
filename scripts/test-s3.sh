#!/usr/bin/env bash
# One S3-compatible server (MinIO) for a whole test run (issue #1373), the way
# scripts/test-redis.sh gives a run one Redis. The attachment S3 backend's tests
# (src/attachments/store/s3.rs) use it through TEST_S3_ENDPOINT,
# TEST_S3_ACCESS_KEY_ID and TEST_S3_SECRET_ACCESS_KEY, and create the buckets they
# need themselves (one with versioning on, one with it off), so any S3-compatible
# server works: point the variables at one to reuse it.
#
#   scripts/test-s3.sh up NAME [OWNER_PID]
#                                  start container NAME; print
#                                  `TEST_S3_ENDPOINT=...`,
#                                  `TEST_S3_ACCESS_KEY_ID=...` and
#                                  `TEST_S3_SECRET_ACCESS_KEY=...` lines, ready
#                                  for `eval`. With OWNER_PID the container is
#                                  labelled as owned by that process, so the
#                                  stale-container sweep (tests/support/pg.rs)
#                                  removes it once it is gone; without it,
#                                  nothing sweeps it
#   scripts/test-s3.sh down NAME   remove the container (fine if gone)
#   scripts/test-s3.sh run CMD...  run CMD with the three variables set: reuse a
#                                  server already named by TEST_S3_ENDPOINT (which
#                                  needs the two key variables too), else
#                                  start one and remove it when CMD exits, even
#                                  on failure
#
# To keep the server across runs:
#   eval "$(scripts/test-s3.sh up okf-mcp-test-s3)"
#   export TEST_S3_ENDPOINT TEST_S3_ACCESS_KEY_ID TEST_S3_SECRET_ACCESS_KEY
#
# The data lives in memory only (a tmpfs): a test server's data is worth nothing
# after the run. The credentials are throwaway values for a server bound to the
# loopback interface.
set -euo pipefail

# Pinned, not `latest`: the tests rely on version listing and multipart listing.
readonly MINIO_IMAGE=quay.io/minio/minio:RELEASE.2025-09-07T16-13-09Z
readonly ACCESS_KEY_ID=test-access-key
readonly SECRET_ACCESS_KEY=test-secret-key-0123456789
# TEST_S3_READY_TIMEOUT lets scripts/test_test_servers.py shorten the wait.
readonly READY_TIMEOUT_SECONDS=${TEST_S3_READY_TIMEOUT:-60}
# shellcheck source=scripts/test-server-lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/test-server-lib.sh"

usage() {
    echo "usage: $0 up NAME [OWNER_PID] | down NAME | run CMD..." >&2
    exit 2
}

# Prints the host port container $1 publishes for 9000.
published_port() {
    docker port "$1" 9000/tcp | head -n 1 | sed 's/.*://'
}

up() {
    local name=$1 owner=${2:-}
    local -a labels
    mapfile -t labels < <(owner_labels "$name" "$owner")

    docker run --detach --name "$name" "${labels[@]}" \
        --publish 127.0.0.1::9000 \
        --tmpfs /data \
        --env MINIO_ROOT_USER="$ACCESS_KEY_ID" \
        --env MINIO_ROOT_PASSWORD="$SECRET_ACCESS_KEY" \
        "$MINIO_IMAGE" server /data >/dev/null

    local port waited=0
    port=$(published_port "$name")
    until curl --silent --fail "http://127.0.0.1:$port/minio/health/ready" >/dev/null 2>&1; do
        if ((waited >= READY_TIMEOUT_SECONDS)); then
            echo "MinIO in $name was not ready after ${READY_TIMEOUT_SECONDS}s" >&2
            docker logs "$name" >&2 || true
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done

    echo "TEST_S3_ENDPOINT=http://127.0.0.1:$port"
    echo "TEST_S3_ACCESS_KEY_ID=$ACCESS_KEY_ID"
    echo "TEST_S3_SECRET_ACCESS_KEY=$SECRET_ACCESS_KEY"
}

down() {
    if docker container inspect "$1" >/dev/null 2>&1; then
        docker rm --force --volumes "$1" >/dev/null
    fi
}

run() {
    if [[ -n ${TEST_S3_ENDPOINT:-} ]]; then
        # A server in use needs its keys too; without them every S3 test would skip.
        : "${TEST_S3_ACCESS_KEY_ID:?set it with TEST_S3_ENDPOINT}"
        : "${TEST_S3_SECRET_ACCESS_KEY:?set it with TEST_S3_ENDPOINT}"
        exec "$@"
    fi
    local name="okf-mcp-test-s3-$$"
    # Set before `up`, so a server that fails to become ready is removed too.
    trap "down '$name'" EXIT
    local started
    # `set -e` inside the substitution: Bash clears errexit there, so without it
    # a failed step in `up` would not stop it and the command would run
    # against a server that never came up.
    started=$(set -e; up "$name" "$$")
    local line
    while IFS= read -r line; do
        local variable=${line%%=*}
        if [[ -z ${!variable:-} ]]; then
            export "$line"
        fi
    done <<<"$started"
    # As in test-redis.sh: the command runs in the background so a signal sent to
    # this script alone is handled at once, and `stop` ends it with TERM.
    child=
    trap 'stop 130' INT
    trap 'stop 143' TERM
    "$@" &
    child=$!
    wait "$child"
}

stop() {
    if [[ -n $child ]]; then
        kill -TERM "$child" 2>/dev/null || true
        wait "$child" 2>/dev/null || true
    fi
    exit "$1"
}

(($# >= 1)) || usage
command=$1
shift
case $command in
up)
    (($# == 1 || $# == 2)) || usage
    up "$@"
    ;;
down)
    (($# == 1)) || usage
    down "$1"
    ;;
run)
    (($# >= 1)) || usage
    run "$@"
    ;;
*) usage ;;
esac
