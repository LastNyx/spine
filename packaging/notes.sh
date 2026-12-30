#!/usr/bin/env bash
# Prints what CHANGELOG.md says about one version, without the heading:
#   packaging/notes.sh 0.1.3
# Exit 1, with the reason on stderr, if there is no such section or it is empty.
set -euo pipefail

if (($# != 1)); then
    echo 'usage: packaging/notes.sh <version>' >&2
    exit 1
fi
changelog=$(dirname -- "$0")/../CHANGELOG.md

# The heading is compared as a whole line of text, not as a pattern.
if ! section=$(VERSION=$1 awk '
    $0 == "## " ENVIRON["VERSION"] { found = 1; inside = 1; next }
    /^## / { inside = 0 }
    inside && (NF || told) { told = 1; print }
    END { exit !found }
' "$changelog"); then
    echo "notes.sh: CHANGELOG.md has no section for $1" >&2
    exit 1
fi
if [[ -z $section ]]; then
    echo "notes.sh: the section for $1 in CHANGELOG.md is empty" >&2
    exit 1
fi
printf '%s\n' "$section"
