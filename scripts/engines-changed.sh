#!/usr/bin/env bash
# Decide whether CI must run the native engines (engine_smoke), and print
# "run=true" or "run=false" for $GITHUB_OUTPUT:
#   bash scripts/engines-changed.sh <base commit>
#
# true for a tag (a release) and when the commits since <base> touch the
# vendored engine crates, the engine smoke test or an engine version in
# Cargo.toml / Cargo.lock. An unknown base (a new branch, a force push) is
# "true" as well: when in doubt, run them.
set -euo pipefail

base="${1:-}"

if [ "${GITHUB_REF_TYPE:-}" = "tag" ]; then
	echo "run=true"
	exit 0
fi
# the weekly schedule has no base and changes nothing: nightly covers it
if [ "${GITHUB_EVENT_NAME:-}" = "schedule" ]; then
	echo "run=false"
	exit 0
fi
if [ -z "$base" ] || ! git cat-file -e "$base^{commit}" 2>/dev/null; then
	echo "run=true"
	exit 0
fi

# three dots: what this side changed since it left the base branch
if ! git diff --quiet "$base...HEAD" -- src-tauri/vendor \
	src-tauri/tests/model_gated/engine_smoke.rs scripts/fetch-engine-models.sh; then
	echo "run=true"
	exit 0
fi

# the versions, not any edit of the two files: they also change with every
# release bump and unrelated dependency update
engine='(llama-cpp|whisper-rs)'
pins() {
	git show "$1:src-tauri/Cargo.toml" | grep -E "^$engine" || true
	git show "$1:src-tauri/Cargo.lock" | grep -E -A 3 "^name = \"$engine" || true
}
if [ "$(pins "$(git merge-base "$base" HEAD)")" != "$(pins HEAD)" ]; then
	echo "run=true"
else
	echo "run=false"
fi
