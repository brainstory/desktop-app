#![allow(linker_messages)]

//! One binary for every model-gated integration test: each file here
//! statically links llama.cpp, whisper.cpp and onnxruntime, so separate
//! test binaries (one per file) linked the whole stack up to six times
//! per `cargo test` / `cargo clippy --all-targets`. Every suite keeps
//! its env-var gate and its own module; run one suite by filtering:
//!
//!     cargo test --test model_gated special_tokens -- --nocapture
//!
//! A suite whose variables are not set is skipped (it prints why and
//! passes), so a plain `cargo test` works without any model files. Set
//! `MODEL_GATED_REQUIRE=1` where a skip would hide a broken setup (a CI
//! job that is supposed to run a suite): a missing variable then fails.
//!
//! The suites share one process, so an unfiltered run with the variables
//! set would start them in parallel - several models loaded at once, on
//! one GPU, each wanting the one llama backend a process may initialise.
//! [`model_lock`] makes them take turns and [`llama_backend`] hands all
//! of them the same backend.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// The path in env var `var`, or None (after saying so) when it is not
/// set and the suite should be skipped. With `MODEL_GATED_REQUIRE` set, a
/// missing variable is a failure instead.
pub(crate) fn gated_path(var: &str, what: &str) -> Option<PathBuf> {
	match std::env::var_os(var) {
		Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
		_ => {
			assert!(
				std::env::var_os("MODEL_GATED_REQUIRE").is_none(),
				"MODEL_GATED_REQUIRE is set but {var} is not: set {var} to {what}"
			);
			eprintln!("skipped: set {var} to {what}");
			None
		}
	}
}

/// Held by every suite that loads a model: one model (and one GPU
/// context) at a time, whatever the test harness's thread count.
pub(crate) fn model_lock() -> MutexGuard<'static, ()> {
	static LOCK: Mutex<()> = Mutex::new(());
	// a suite that failed must not fail the others through the lock
	LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// The process's llama backend: llama.cpp allows one initialisation, so
/// the suites share it instead of each calling `LlamaBackend::init`.
pub(crate) fn llama_backend() -> Arc<llama_cpp_2::llama_backend::LlamaBackend> {
	static BACKEND: OnceLock<Arc<llama_cpp_2::llama_backend::LlamaBackend>> = OnceLock::new();
	Arc::clone(BACKEND.get_or_init(|| {
		Arc::new(
			llama_cpp_2::llama_backend::LlamaBackend::init().expect("failed to init llama backend"),
		)
	}))
}

mod apple_stt_smoke;
mod engine_smoke;
mod model_prompts;
mod special_tokens;
mod speech_pipeline;
