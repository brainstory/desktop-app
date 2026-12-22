#!/usr/bin/env bash
# Download the two tiny models the engine smoke test runs
# (src-tauri/tests/model_gated/engine_smoke.rs) into the given directory:
#   bash scripts/fetch-engine-models.sh <dir>
# Used by the CI and nightly workflows.
#
# Immutable revisions and sha256 pins: these files go straight into the
# native whisper.cpp and llama.cpp parsers, so a changed upstream file
# fails here instead of being cached.
#   whisper-tiny.en.bin: ggerganov/whisper.cpp ggml-tiny.en.bin
#   tiny.gguf: stories260K, a ~1MB llama used by upstream llama.cpp tests
set -euo pipefail

dir="${1:?usage: fetch-engine-models.sh <dir>}"
mkdir -p "$dir"
while read -r sha file url; do
	curl -fL --retry 3 -o "$dir/$file" "$url"
	# hash stdin: with a path argument, GNU sha256sum prefixes the line
	# with "\" when the path has a backslash (RUNNER_TEMP on Windows),
	# and the comparison below fails on a correct file
	if command -v sha256sum >/dev/null; then
		got=$(sha256sum <"$dir/$file" | cut -d' ' -f1)
	else
		got=$(shasum -a 256 <"$dir/$file" | cut -d' ' -f1)
	fi
	if [ "$got" != "$sha" ]; then
		echo "::error::$file sha256 $got does not match the pin $sha"
		rm -rf "$dir"
		exit 1
	fi
done <<'PINS'
921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f whisper-tiny.en.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-tiny.en.bin
270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d tiny.gguf https://huggingface.co/ggml-org/models/resolve/499bc8821c6b12b4e53c5bffcb21ec206f212d81/tinyllamas/stories260K.gguf
PINS
