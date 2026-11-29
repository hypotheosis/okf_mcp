#!/usr/bin/env bash
# check-js.sh [dir...]
#
# Syntax-checks every .js file under the given directories (default: the
# directories the binary embeds, src/http/ui and src/http/read; build.rs embeds
# both). A broken string in a console script breaks the whole page that loads
# it, and only test-ui used to notice (#1057).
#
# Each file is parsed as an ES module (`node --input-type=module --check` on
# stdin): the console's scripts are modules, and a classic script (sw.js, the
# reader's theme.js and names.js) also parses as one. On a syntax error it
# prints the file name and node's message, and the exit status is 1 after every
# file has been tried. A missing node is a failure, not a skip: unlike
# `just test-worker`, this check is part of lint, and lint must not pass
# without having looked. A directory that cannot be listed (missing or
# unreadable) fails too: the check fails closed when discovery is incomplete.
set -euo pipefail
cd "$(dirname "$0")/.."

command -v node >/dev/null 2>&1 || {
    echo "check-js: node is not installed; lint parses the console's JavaScript with it" >&2
    exit 1
}

dirs=("$@")
[ "${#dirs[@]}" -gt 0 ] || dirs=(src/http/ui src/http/read)

# Discovery goes to a file first: a failure of find inside a process
# substitution would be lost, and the check would pass over files it never saw.
listing=$(mktemp)
trap 'rm -f "$listing"' EXIT
find "${dirs[@]}" -type f -name '*.js' -print0 >"$listing" \
    || { echo "check-js: could not list every .js file under ${dirs[*]}" >&2; exit 1; }
sort -z -o "$listing" "$listing"

status=0
count=0
while IFS= read -r -d '' file; do
    count=$((count + 1))
    if ! message=$(node --input-type=module --check <"$file" 2>&1); then
        # Node names the file "[stdin]"; the first lines hold the message and the caret.
        echo "check-js: syntax error in $file" >&2
        sed 's/^\[stdin\]/'"$(printf '%s' "$file" | sed 's/[&/\]/\\&/g')"'/' <<<"$message" | head -6 >&2
        status=1
    fi
done <"$listing"
[ "$count" -gt 0 ] || { echo "check-js: no .js files under ${dirs[*]}" >&2; exit 1; }
[ "$status" -eq 0 ] && echo "check-js: $count files parse"
exit "$status"
