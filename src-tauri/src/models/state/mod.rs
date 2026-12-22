//! Runtime state: engines, statuses, load/swap/rollback, download
//! bookkeeping.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tauri::AppHandle;

use super::ai_settings::AiSettings;
use super::catalog::ModelSpec;
use super::download::{hf_blob_path, hf_hub_cache_candidates};
use crate::db::Db;
use crate::llm::LocalLlm;
use crate::stt::SttEngine;

/// A download's pause control: the token the running transfer polls,
/// plus the progress it stopped at. A `paused` entry survives its task
/// (until a resume, a cancel, a finished download or a delete) so the
/// Resume affordance can show where the transfer will continue.
#[derive(Clone)]
pub struct PauseEntry {
	pub token: Arc<AtomicBool>,
	pub pct: f64,
	pub paused: bool,
}

pub struct Runtime {
	pub backend: Option<Arc<llama_cpp_2::llama_backend::LlamaBackend>>,
	pub llm: Option<Arc<LocalLlm>>,
	pub stt: Option<Arc<SttEngine>>,
}

/// Lifecycle of one engine slot. Serialized lowercase so the existing
/// frontend contract (`state === "ready"` etc.) is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub enum EngineState {
	Ready,
	Loading,
	Error,
	Missing,
	External,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, ts_rs::TS)]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub struct EngineStatus {
	pub state: EngineState,
	#[serde(skip_serializing_if = "Option::is_none")]
	#[ts(optional)]
	pub model_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	#[ts(optional)]
	pub error: Option<String>,
	/// load progress in 0..=1 while `state == Loading` (absent when the
	/// backend reports none)
	#[serde(skip_serializing_if = "Option::is_none")]
	#[ts(optional)]
	pub progress: Option<f32>,
}

impl EngineStatus {
	pub fn new(state: EngineState, model_id: Option<&str>, error: Option<&str>) -> Self {
		Self {
			state,
			model_id: model_id.map(|s| s.into()),
			error: error.map(|s| s.into()),
			progress: None,
		}
	}

	/// Usable. For the local LLM that includes one unloaded for being
	/// idle: it loads again by itself on the next message, so nobody
	/// has to do anything about it (see `idle.rs`).
	pub fn ready(model_id: Option<&str>) -> Self {
		Self::new(EngineState::Ready, model_id, None)
	}

	pub fn loading(model_id: &str) -> Self {
		Self::new(EngineState::Loading, Some(model_id), None)
	}

	pub fn error(model_id: Option<&str>, error: &str) -> Self {
		Self::new(EngineState::Error, model_id, Some(error))
	}

	pub fn missing() -> Self {
		Self::new(EngineState::Missing, None, None)
	}

	pub fn external() -> Self {
		Self::new(EngineState::External, None, None)
	}
}

/// The stretch of startup in which the LLM reads `loading` although its
/// load waits behind the migration and the speech model. Carries the
/// settings generation startup planned at: a load decided by a later
/// save is a different one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartupLoad {
	/// nothing announced, or the load has begun
	None,
	Announced(u64),
	/// cancelled before it began: startup skips it
	Cancelled(u64),
}

pub struct AppState {
	pub db: Db,
	pub data_dir: PathBuf,
	/// Authoritative read-through cache of the AI settings (three
	/// keychain reads plus a dozen DB rows on every load). Every write
	/// goes through [`Self::mutate_ai_settings`], which loads, patches,
	/// persists and publishes under this one mutex, so two concurrent
	/// partial updates can never overwrite each other's fields with
	/// stale snapshots. Lock ordering: this mutex before the db
	/// connection lock, never the reverse.
	pub ai_settings_cache: std::sync::Mutex<Option<AiSettings>>,
	/// Bumped on every successful publish by
	/// [`Self::mutate_ai_settings`]; callers can compare the returned
	/// generation against a later read to detect intervening writes.
	pub ai_settings_generation: AtomicU64,
	/// The settings generation at which the LLM's routing (mode, model,
	/// context window) last changed. A load of that slot decided at
	/// generation G is obsolete only when this is newer than G: a commit
	/// that touched nothing the LLM loads from (a speech-model
	/// activation, a secret, a language) must not retire an LLM load in
	/// flight - nothing would load the engine again.
	pub llm_settings_generation: AtomicU64,
	/// The same for speech-to-text routing (mode + URL presence, engine,
	/// model).
	pub stt_settings_generation: AtomicU64,
	pub runtime: std::sync::Mutex<Runtime>,
	/// Shared (`Arc`) so the model-load progress callback, which must be
	/// `'static`, can record progress in the status itself.
	pub llm_status: Arc<std::sync::Mutex<EngineStatus>>,
	pub stt_status: std::sync::Mutex<EngineStatus>,
	/// Cancel token for the in-flight LLM generation. Only generations use
	/// this - downloads get their own token in `download_cancels`.
	pub generation_cancel: std::sync::Mutex<Arc<AtomicBool>>,
	/// Cancel token for the in-flight transcription (whisper, Apple
	/// Speech or the external endpoint). Its own token, for the same
	/// reason as the generation one.
	pub transcription_cancel: std::sync::Mutex<Arc<AtomicBool>>,
	/// model id -> progress percentage for in-flight downloads
	pub download_progress: std::sync::Mutex<std::collections::HashMap<String, f64>>,
	/// model id -> cancel token for in-flight downloads
	pub download_cancels: std::sync::Mutex<std::collections::HashMap<String, Arc<AtomicBool>>>,
	/// model id -> pause control for in-flight (or paused) downloads:
	/// `paused` entries outlive their transfer task so the UI can offer
	/// Resume from the recorded progress.
	pub download_pauses: std::sync::Mutex<std::collections::HashMap<String, PauseEntry>>,
	/// guards so only one load per engine kind runs at a time
	pub llm_loading: AtomicBool,
	/// set by the cancel_model_load command; the model-load progress
	/// callback checks it (it holds a clone) and aborts the load when
	/// set
	pub llm_load_cancel: std::sync::Arc<AtomicBool>,
	pub stt_loading: AtomicBool,
	/// LLM generations started but not finished: a model switch waits
	/// for this to drain (bounded, then it aborts the switch) instead of
	/// vacating memory a live generation still maps. A generation that
	/// only waits for a model to load is not counted here, see
	/// `pending_generations`
	pub active_generations: std::sync::atomic::AtomicUsize,
	/// generation commands accepted but not answered, whatever they are
	/// doing (preparing, waiting for a model to load, between two
	/// passes): the quick-capture shortcut refuses to navigate one into
	/// the void. Nothing may wait for this to drain - a load would wait
	/// for the generation that waits for it
	pub pending_generations: std::sync::atomic::AtomicUsize,
	/// when the tray icon is hidden, closing the window quits the app
	/// (otherwise it would keep running with no way to reach it)
	pub quit_on_close: AtomicBool,
	/// when the local LLM was last loaded or used, for the idle unload
	/// (see `idle.rs`)
	pub llm_last_used: std::sync::Mutex<std::time::Instant>,
	/// the engine the last idle unload took out; says something about
	/// now only while the LLM is `ready` with nothing resident
	pub(crate) idle_llm: std::sync::Mutex<Option<idle::IdleLlm>>,
	/// the LLM load startup announced but has not begun, so it can be
	/// cancelled before it holds the slot
	pub(crate) startup_llm_load: std::sync::Mutex<StartupLoad>,
	/// shutdown began: new database writes refuse to start so the exit
	/// path can wait out the in-flight ones instead of cutting them off
	pub shutting_down: AtomicBool,
	/// on-disk record of the native loads in progress, for a load that
	/// ends the process (see `load_guard.rs`)
	pub(crate) load_guard: crate::models::load_guard::LoadGuard,
}

/// Whisper reads the model file fresh on each load: after a failed
/// reload of the active model (its engine already dropped), retrying the
/// same model recovers from a transient failure (339b19e).
const STT_ROLLBACK_ON_SAME: bool = true;
/// A same-model LLM load only happens for a different context window
/// (the already-loaded check covers an identical one), and the rollback
/// rebuilds the engine at the window it had before - so it is never the
/// identical load that just failed. Without it a cancelled or failed
/// context change would leave the app with no model at all.
const LLM_ROLLBACK_ON_SAME: bool = true;

/// The model to restore after `failed` did not load: the previously
/// loaded one - unless that is `failed` itself and the engine kind does
/// not retry an identical load.
fn rollback_candidate(
	prev: Option<ModelSpec>,
	failed: &ModelSpec,
	rollback_on_same: bool,
) -> Option<ModelSpec> {
	prev.filter(|prev| rollback_on_same || prev.id != failed.id)
}

/// Exclusive use of one engine slot (the `llm_loading`/`stt_loading`
/// flag) for work other than a load, e.g. the model loader unloading an
/// engine. Released on drop.
pub struct EngineSlotClaim<'a> {
	flag: &'a AtomicBool,
}

impl<'a> EngineSlotClaim<'a> {
	/// Wait for an in-flight load of this slot to finish, then hold the
	/// slot. An unload racing a running load is undone when the load
	/// installs its engine, leaving a runtime that contradicts the
	/// reported status. Returns None after `max_wait` (a load that long
	/// is wedged): a timed-out caller must ABORT - mutating without the
	/// claim would race whatever still holds the slot, so the holder
	/// keeps the slot and the caller leaves the runtime untouched.
	pub fn acquire(flag: &'a AtomicBool, max_wait: std::time::Duration) -> Option<Self> {
		let deadline = std::time::Instant::now() + max_wait;
		loop {
			if !flag.swap(true, Ordering::SeqCst) {
				return Some(Self { flag });
			}
			if std::time::Instant::now() >= deadline {
				log::warn!("engine slot still busy after {max_wait:?}; aborting without the claim");
				return None;
			}
			std::thread::sleep(std::time::Duration::from_millis(50));
		}
	}

	/// Claim the slot only if it is free right now (a load refuses a
	/// second concurrent request instead of queueing behind the first).
	pub fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
		if flag.swap(true, Ordering::SeqCst) {
			None
		} else {
			Some(Self { flag })
		}
	}

	/// Release now, e.g. right before starting a load that claims the
	/// slot itself.
	pub fn release(self) {}
}

impl Drop for EngineSlotClaim<'_> {
	fn drop(&mut self) {
		self.flag.store(false, Ordering::SeqCst);
	}
}

/// One engine kind's home in the runtime, so the generic load/swap
/// flow stays independent of the engine type (and testable against a
/// stand-in slot with fake engines).
pub(crate) trait EngineSlot<E> {
	/// The resident engine, if any.
	fn installed(&self) -> Option<Arc<E>>;
	/// Drop the resident engine (peak memory stays at one model).
	fn vacate(&self);
	/// Make `engine` the resident one.
	fn install(&self, engine: Arc<E>);
}

/// The whisper slot: `runtime.stt` behind its lock.
pub(crate) struct SttSlot<'a>(pub &'a AppState);

impl EngineSlot<SttEngine> for SttSlot<'_> {
	fn installed(&self) -> Option<Arc<SttEngine>> {
		lock(&self.0.runtime).stt.clone()
	}
	fn vacate(&self) {
		// taken under the lock, dropped after it: freeing an engine's
		// native memory must not stall everyone reading the runtime
		let previous = lock(&self.0.runtime).stt.take();
		drop(previous);
	}
	fn install(&self, engine: Arc<SttEngine>) {
		let previous = lock(&self.0.runtime).stt.replace(engine);
		drop(previous);
	}
}

/// The local LLM slot: `runtime.llm` behind its lock.
pub(crate) struct LlmSlot<'a>(pub &'a AppState);

impl EngineSlot<LocalLlm> for LlmSlot<'_> {
	fn installed(&self) -> Option<Arc<LocalLlm>> {
		lock(&self.0.runtime).llm.clone()
	}
	fn vacate(&self) {
		let previous = lock(&self.0.runtime).llm.take();
		drop(previous);
	}
	fn install(&self, engine: Arc<LocalLlm>) {
		self.0.touch_llm();
		let previous = lock(&self.0.runtime).llm.replace(engine);
		drop(previous);
	}
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	// A poisoned lock still holds usable state; recover instead of
	// panicking on every later call.
	mutex.lock().unwrap_or_else(|e| e.into_inner())
}

mod cache;
mod idle;
mod loading;

pub use cache::MutateFailure;
pub(crate) use idle::unload_after;
pub(crate) use loading::{GENERATION_BUSY, LOAD_CANCELLED};

impl AppState {
	pub fn new(db: Db, data_dir: PathBuf) -> Self {
		Self {
			load_guard: crate::models::load_guard::LoadGuard::open(&data_dir),
			db,
			data_dir,
			ai_settings_cache: std::sync::Mutex::new(None),
			ai_settings_generation: AtomicU64::new(0),
			llm_settings_generation: AtomicU64::new(0),
			stt_settings_generation: AtomicU64::new(0),
			runtime: std::sync::Mutex::new(Runtime {
				backend: None,
				llm: None,
				stt: None,
			}),
			llm_status: Arc::new(std::sync::Mutex::new(EngineStatus::new(
				EngineState::Missing,
				None,
				None,
			))),
			stt_status: std::sync::Mutex::new(EngineStatus::new(EngineState::Missing, None, None)),
			generation_cancel: std::sync::Mutex::new(Arc::new(AtomicBool::new(false))),
			transcription_cancel: std::sync::Mutex::new(Arc::new(AtomicBool::new(false))),
			download_progress: std::sync::Mutex::new(std::collections::HashMap::new()),
			download_cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
			download_pauses: std::sync::Mutex::new(std::collections::HashMap::new()),
			llm_loading: AtomicBool::new(false),
			llm_load_cancel: std::sync::Arc::new(AtomicBool::new(false)),
			active_generations: std::sync::atomic::AtomicUsize::new(0),
			pending_generations: std::sync::atomic::AtomicUsize::new(0),
			stt_loading: AtomicBool::new(false),
			quit_on_close: AtomicBool::new(false),
			llm_last_used: std::sync::Mutex::new(std::time::Instant::now()),
			idle_llm: std::sync::Mutex::new(None),
			startup_llm_load: std::sync::Mutex::new(StartupLoad::None),
			shutting_down: AtomicBool::new(false),
		}
	}

	pub fn models_dir(&self) -> PathBuf {
		self.data_dir.join("models")
	}

	pub fn model_path(&self, spec: &ModelSpec) -> PathBuf {
		self.models_dir().join(spec.filename)
	}

	/// Where this model's file can be loaded from, if anywhere: the
	/// app-managed copy first, then a file already present in the
	/// HuggingFace hub cache (our own download, or one another tool
	/// made) - see [`hub_cache_file`] for which cache files qualify.
	pub fn resolve_model_file(&self, spec: &ModelSpec) -> Option<PathBuf> {
		let app_copy = self.model_path(spec);
		if app_copy.is_file() {
			return Some(app_copy);
		}
		if cfg!(test) {
			// The hub cache is shared with other tools and may hold the
			// developer's real models: consulting it would make catalog
			// decisions (and these tests) machine-dependent. Tests only
			// ever see the app-managed copy in their temp dirs.
			return None;
		}
		hf_hub_cache_candidates()
			.iter()
			.find_map(|cache| hub_cache_file(cache, spec))
	}

	/// True when `generation` is obsolete for the LLM slot: its routing
	/// changed in a later commit, so work decided at `generation` must
	/// not install or publish anything.
	pub(crate) fn llm_settings_stale(&self, generation: u64) -> bool {
		self.llm_settings_generation.load(Ordering::SeqCst) > generation
	}

	/// [`Self::llm_settings_stale`] for the speech-to-text slot.
	pub(crate) fn stt_settings_stale(&self, generation: u64) -> bool {
		self.stt_settings_generation.load(Ordering::SeqCst) > generation
	}

	/// Why `spec` cannot be deleted right now as far as downloads go, if
	/// anything: its download is still running, or just finished and is
	/// about to auto-load (the cancel entry holds until that load is
	/// done). Download bookkeeping only - loads of the engine kind are
	/// excluded by the engine slot claim the delete runs under.
	pub fn delete_blocked_by_download(&self, spec: &ModelSpec) -> Option<&'static str> {
		if lock(&self.download_progress).contains_key(spec.id) {
			return Some("model is currently downloading");
		}
		if lock(&self.download_cancels).contains_key(spec.id) {
			return Some("model is still being set up - try again in a moment");
		}
		None
	}

	/// A model is downloaded when its main file AND every companion
	/// file (multi-file ONNX models) resolve.
	pub fn is_model_downloaded(&self, spec: &ModelSpec) -> bool {
		spec.all_file_specs()
			.iter()
			.all(|file| self.resolve_model_file(file).is_some())
	}

	/// The folder a multi-file model loads from, given its resolved main
	/// file: the main file's own folder when every companion resolves
	/// there (the normal case - downloads publish them side by side),
	/// otherwise `models/<id>/` populated with links to wherever each
	/// file resolved (a cache another tool laid out differently). `None`
	/// when a companion is missing.
	pub fn model_dir_for(&self, spec: &ModelSpec, main: &Path) -> Option<PathBuf> {
		let companions: Vec<(ModelSpec, PathBuf)> = spec
			.companion_specs()
			.into_iter()
			.map(|c| self.resolve_model_file(&c).map(|path| (c, path)))
			.collect::<Option<_>>()?;
		let main_dir = main.parent()?;
		if companions
			.iter()
			.all(|(_, path)| path.parent() == Some(main_dir))
		{
			return Some(main_dir.to_path_buf());
		}
		let dir = self.models_dir().join(spec.id);
		std::fs::create_dir_all(&dir).ok()?;
		let mut files = vec![(spec.clone(), main.to_path_buf())];
		files.extend(companions);
		for (file, source) in files {
			let link = dir.join(file.filename);
			let _ = std::fs::remove_file(&link);
			if link_or_copy(&source, &link).is_err() {
				log::warn!("could not link {} into {}", source.display(), dir.display());
				return None;
			}
		}
		Some(dir)
	}

	/// Cancel the LLM load startup announced and has not begun; returns
	/// whether there was one. Reported like any other cancelled first
	/// load.
	pub(crate) fn cancel_announced_llm_load(&self, events: &dyn crate::StatusEvents) -> bool {
		// Asked before claiming too: once the announced load has begun it
		// must not find the slot busy with this check.
		if !matches!(*lock(&self.startup_llm_load), StartupLoad::Announced(_)) {
			return false;
		}
		// with the slot taken, whatever holds it is what gets cancelled
		let Some(_claim) = EngineSlotClaim::try_acquire(&self.llm_loading) else {
			return false;
		};
		{
			let mut status = lock(&self.llm_status);
			let mut startup = lock(&self.startup_llm_load);
			let StartupLoad::Announced(generation) = *startup else {
				return false;
			};
			if status.state != EngineState::Loading {
				return false;
			}
			*startup = StartupLoad::Cancelled(generation);
			*status = EngineStatus::error(status.model_id.as_deref(), LOAD_CANCELLED);
		}
		self.emit_llm_status_events(events);
		true
	}

	/// The LLM load planned at `generation` is about to begin: end its
	/// announcement. False when it was cancelled before it got here.
	/// Call with the slot claimed.
	pub(crate) fn begin_announced_llm_load(&self, generation: u64) -> bool {
		let mut startup = lock(&self.startup_llm_load);
		match *startup {
			StartupLoad::Announced(planned) | StartupLoad::Cancelled(planned)
				if planned == generation =>
			{
				let cancelled = matches!(*startup, StartupLoad::Cancelled(_));
				*startup = StartupLoad::None;
				!cancelled
			}
			_ => true,
		}
	}

	pub fn emit_llm_status(&self, app: &AppHandle) {
		self.emit_llm_status_events(&crate::AppStatusEvents(app));
	}

	/// [`Self::emit_llm_status`] over an injectable event sink.
	pub(crate) fn emit_llm_status_events(&self, events: &dyn crate::StatusEvents) {
		let status = lock(&self.llm_status).clone();
		events.llm_status(&status);
	}

	pub fn emit_stt_status(&self, app: &AppHandle) {
		self.emit_stt_status_events(&crate::AppStatusEvents(app));
	}

	/// [`Self::emit_stt_status`] over an injectable event sink.
	pub(crate) fn emit_stt_status_events(&self, events: &dyn crate::StatusEvents) {
		let status = lock(&self.stt_status).clone();
		events.stt_status(&status);
	}
}

/// `spec`'s file inside one HuggingFace hub cache directory
/// (`models--<org>--<repo>/snapshots/<rev>/<filename>`), restricted to
/// copies that can be the pinned file:
///
/// 1. a snapshot entry that resolves to `blobs/<pinned sha256>` - the
///    content-addressed name our own verified downloads (and
///    huggingface tooling, for the same bytes) use - wins over
///    everything else, whichever snapshot is newest;
/// 2. otherwise the newest snapshot entry with exactly the pinned size
///    (hardlinked or copied layouts, where the link to the blob cannot
///    be followed).
///
/// A file with the pinned name but another size is some other revision
/// or a truncated download: it is never handed to a native model
/// parser, and it no longer shadows a good copy in an older snapshot.
fn hub_cache_file(cache: &Path, spec: &ModelSpec) -> Option<PathBuf> {
	let repo_dir = cache.join(format!("models--{}", spec.repo.replace('/', "--")));
	let pinned_blob = std::fs::canonicalize(hf_blob_path(cache, spec)).ok();
	let mut same_size: Option<(std::time::SystemTime, PathBuf)> = None;
	for entry in std::fs::read_dir(repo_dir.join("snapshots"))
		.ok()?
		.flatten()
	{
		let candidate = entry.path().join(spec.filename);
		let Ok(metadata) = std::fs::metadata(&candidate) else {
			continue;
		};
		if !metadata.is_file() || metadata.len() != spec.size_bytes {
			continue;
		}
		if pinned_blob.is_some() && std::fs::canonicalize(&candidate).ok() == pinned_blob {
			return Some(candidate);
		}
		let modified = entry
			.metadata()
			.ok()
			.and_then(|m| m.modified().ok())
			.unwrap_or(std::time::SystemTime::UNIX_EPOCH);
		if same_size.as_ref().is_none_or(|(t, _)| modified > *t) {
			same_size = Some((modified, candidate));
		}
	}
	same_size.map(|(_, path)| path)
}

/// Make `link` point at `source`: a symlink on unix; on Windows a
/// symlink when permitted, else a hardlink, else a copy.
fn link_or_copy(source: &Path, link: &Path) -> std::io::Result<()> {
	#[cfg(target_family = "unix")]
	{
		std::os::unix::fs::symlink(source, link)
	}
	#[cfg(target_os = "windows")]
	{
		std::os::windows::fs::symlink_file(source, link)
			.or_else(|_| std::fs::hard_link(source, link))
			.or_else(|_| std::fs::copy(source, link).map(|_| ()))
	}
}

#[cfg(test)]
mod delete_flow_tests;
#[cfg(test)]
mod hub_cache_tests;
#[cfg(test)]
mod load_path_tests;
#[cfg(test)]
mod multi_file_tests;
#[cfg(test)]
mod rollback_tests;
#[cfg(test)]
mod settings_cache_tests;
#[cfg(test)]
mod slot_claim_tests;
#[cfg(test)]
mod swap_flow_tests;
