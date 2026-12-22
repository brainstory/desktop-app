#!/usr/bin/env bash
# Local Windows cross-compile (macOS -> x86_64-pc-windows-msvc) via cargo-xwin.
# The real Windows builds run on GitHub Actions windows runners (native MSVC);
# this script is only for iterating locally without a Windows machine.
#
# Requirements (one-time):
#   brew install llvm lld makensis cmake ninja
#   rustup target add x86_64-pc-windows-msvc
#   cargo install cargo-xwin
#
# One build, and a failure is a failure. (An earlier version built twice and
# reported any failure of the first pass as "expected": whisper-rs-sys 0.15
# emitted a link directive for ggml-blas.lib when the HOST was macOS, and a
# stub archive was dropped in between the passes. The vendored whisper-rs-sys
# only links ggml-blas under its unused `openblas` feature, so neither the
# second pass nor the stub is needed.)
set -euo pipefail
cd "$(dirname "$0")/.."

LLVM="$(brew --prefix llvm)"
LLD="$(brew --prefix lld)"
export PATH="$HOME/.cargo/bin:$LLVM/bin:$LLD/bin:$PATH"

# No RUSTFLAGS here: a second ggml in the program must fail the link (see
# src-tauri/.cargo/config.toml), so there is no /FORCE:MULTIPLE to pass.

# The installer normally carries Microsoft's C++ runtime DLLs
# (bundle.windows.bundleVCRuntime), which the bundler copies out of a Visual
# Studio install. A Mac has none, and the bundler then fails after the whole
# build. Point VCTOOLS_REDIST_DIR at a copy of VC/Redist/MSVC to include
# them; without it this local installer needs the VC++ Redistributable on
# the PC it is tried on.
CONFIG=()
if [ -z "${VCTOOLS_REDIST_DIR:-}" ]; then
  echo "VCTOOLS_REDIST_DIR is not set: the installer will not include the VC++ runtime" >&2
  CONFIG=(--config '{"bundle":{"windows":{"bundleVCRuntime":false}}}')
fi

# --no-sign: a local iteration build needs no updater signature, and without
# it the bundler fails after the whole build demanding
# TAURI_SIGNING_PRIVATE_KEY (createUpdaterArtifacts is on). The release key
# is deliberately NOT loaded here: every Cargo build script, the frontend
# build and pnpm would inherit it - the exposure release.yml avoids by
# building keyless and signing in a separate step. To sign an installer
# anyway, do it afterwards, with the key set for that one command only:
#   TAURI_SIGNING_PRIVATE_KEY="$(cat ~/.tauri/brainstory.key)" \
#   TAURI_SIGNING_PRIVATE_KEY_PASSWORD="" \
#     node_modules/.bin/tauri signer sign <installer.exe>
pnpm tauri build --runner cargo-xwin --target x86_64-pc-windows-msvc --bundles nsis --no-sign \
  ${CONFIG[@]+"${CONFIG[@]}"}
