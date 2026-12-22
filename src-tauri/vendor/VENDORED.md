# Vendored whisper-rs

whisper-rs and whisper-rs-sys live here instead of coming from crates.io so
that whisper.cpp can be built against **the same ggml as llama.cpp**. Two
copies of ggml in one binary collide (duplicate symbols; the linker keeps
one copy of each function for both engines), and once the copies drift
apart the engines crash - e.g. llama-cpp-sys-2 0.1.158 (ggml 0.24) aborts on
`GGML_ASSERT(a->op == GGML_OP_FLASH_ATTN_EXT)` when linked next to
whisper-rs-sys 0.15's ggml 0.9.5, whose op enum is numbered differently.

## Origins

| Path | Source | Version |
| --- | --- | --- |
| `whisper-rs/` | crates.io `whisper-rs` | 0.16.0 (codeberg.org/tazz4843/whisper-rs @ 7558e1b) |
| `whisper-rs-sys/` (Rust parts) | crates.io `whisper-rs-sys` | 0.15.0 |
| `whisper-rs-sys/whisper.cpp/` | github.com/ggml-org/whisper.cpp | 6e4ab85 (2026-09-28, master) |

whisper.cpp 6e4ab85 bundles ggml 0.25.1, but its library code is identical
to a44e078 (2026-09-22, the last commit written for ggml 0.24.0) apart from
one fix in `src/whisper.cpp` (language auto-detection honours the abort
callback), which uses no new ggml API - so it builds against llama's ggml
0.24.

Only the parts of whisper.cpp the library build needs are kept: `CMakeLists.txt`,
`cmake/`, `include/`, `src/`, `LICENSE`, and `bindings/javascript/package-tmpl.json`
(read by its CMake when built standalone). Its bundled `ggml/` is deliberately
not vendored: ggml comes from llama-cpp-sys-2.

Licenses: whisper-rs is released into the public domain (Unlicense), whisper.cpp
is MIT (`whisper-rs-sys/whisper.cpp/LICENSE`).

## Local changes

Every change to the upstream files is in this repository's git history on
top of the commit that added them unmodified ("Vendor whisper-rs ..."). In
short (marked `Brainstory:` in the code):

In `whisper-rs/`:

- `src/whisper_params.rs`: `FullParams` owns what it hands to C. Upstream
  leaked the abort closure (`Box::into_raw`, with everything it captured)
  and the language `CString` on every call; both are now held by the params,
  shared with their clones, and freed with them.
- `src/whisper_params.rs`: `set_abort_callback_safe`'s trampoline cast the
  double-boxed closure to `*mut F`, so any capturing closure read a heap
  address as its captured state and the first abort poll returned true -
  whisper_encode aborted with error -6 on every CI runner (the progress
  callback's trampoline has the correct `*mut Box<dyn FnMut ...>` form;
  the abort one now matches it).

In `whisper-rs-sys/`:

- `Cargo.toml`: depends on `llama-cpp-sys-2` (same exact version as the app's
  pin). That makes cargo pass `DEP_LLAMA_GGML_CMAKE_DIR`, the ggml CMake
  package llama-cpp-sys-2 installs and exports for this purpose.
- `build.rs`: configures whisper.cpp with `WHISPER_USE_SYSTEM_GGML=ON` and
  `ggml_DIR` pointing at that package (approach from whisper-rs PR #260,
  using llama's ggml instead of a system-installed one); generates bindings
  against its headers; links only `libwhisper`, never a `ggml*` library; and
  reads whisper.cpp's newer `set(WHISPER_VERSION_MAJOR ...)` version format.
  Because no ggml is built here, the features that selected a ggml backend
  (`cuda`, `hipblas`, `vulkan`, `openblas`, `intel-sycl`) stop the build with
  an explanation: a GPU backend has to be enabled on llama-cpp-sys-2, whose
  ggml whisper.cpp then uses. `metal` still works (llama's ggml carries Metal
  on macOS).
- `wrapper.h`: includes `<ggml.h>` from that package.
- `src/lib.rs`: `extern crate llama_cpp_sys_2` so rustc links llama's ggml
  after libwhisper (static archives resolve left to right on Linux).

## transcribe-rs

`transcribe-rs/` is crates.io `transcribe-rs` 0.3.12 (MIT), with sample
audio and its standalone Cargo.lock omitted. Its library source is unchanged.
Upstream declares `env_logger = "0.10.0"` as a normal dependency even though
only examples and tests use it. That pulled the unmaintained humantime crate
into the app (RUSTSEC-2026-0542). The vendored manifests move env_logger to
dev-dependencies 0.11.12, whose timestamp feature uses Jiff instead.

Remove this override when an upstream release stops exposing the logger as a
normal dependency. The app's exact 0.3.12 pin and the model-gated speech tests
still apply.

## Updating

- llama-cpp-2 / llama-cpp-sys-2: bump the app's pins (`llama-cpp-2` is
  declared twice: Windows builds it without OpenMP) and the version in
  `whisper-rs-sys/Cargo.toml` together, then pick the whisper.cpp commit whose
  `ggml/CMakeLists.txt` has the same `GGML_VERSION_*` as llama.cpp's.
- Run the env-gated engine tests against real models (README, "Manual model
  tests") before merging: they are the only proof both engines still work.
  Pull-request CI does **not** run them - it runs `cargo test --lib`, which
  loads the VAD model through whisper.cpp but never transcribes with whisper
  or generates with llama - and the release workflow depends only on that CI.
  `engine_smoke` and `speech_pipeline` run in the nightly workflow, i.e.
  after the merge: a pin bump that compiles can pass CI and still abort at
  run time, so do not tag a release from such a change before the manual
  run (or a nightly run on it) has passed.
