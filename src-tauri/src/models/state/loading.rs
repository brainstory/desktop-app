//! Engine lifecycle: loading local models into the runtime slots,
//! swapping with rollback, and the exclusive delete flow.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tauri::AppHandle;

use super::{
	lock, rollback_candidate, AppState, EngineSlot, EngineSlotClaim, EngineState, EngineStatus,
	LlmSlot, SttSlot, LLM_ROLLBACK_ON_SAME, STT_ROLLBACK_ON_SAME,
};
use crate::llm::LocalLlm;
use crate::models::{find_model, ModelKind, ModelSpec};
use crate::stt::SttEngine;

/// How long an LLM switch waits for in-flight generations to drain
/// before aborting, and how often it polls (the cadence
/// `EngineSlotClaim::acquire` uses). A generation can legitimately run
/// for minutes on slow hardware; past this bound the switch fails with
/// a "try again" error instead of holding the loader thread (and the
/// awaited activate command) any longer.
pub(super) const GENERATION_DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
const SLOT_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The error of a switch refused because a generation was still using
/// the resident engine when the drain wait expired. The model loader
/// recognises it and tries again (the settings are already committed).
pub(crate) const GENERATION_BUSY: &str =
	"a generation is still running; try again when it finishes";

/// The error of a load the user cancelled: an outcome of its own, not a
/// failure of the model.
pub(crate) const LOAD_CANCELLED: &str = "model load cancelled";

/// The error of a load retired by newer settings for its engine kind.
const STALE_LOAD: &str = "settings changed while the model was loading - it was not activated";

const SLOT_BUSY: &str = "a model is already loading - try again in a moment";

/// How often a load that ended with nothing settled (see
/// [`LoadOutcome::abandoned`]) re-reconciles its slot before giving up;
/// each further round needs yet another settings change landing in the
/// middle of the previous one.
const MAX_SETTLE_ATTEMPTS: u32 = 3;

/// The result of one claimed load attempt.
pub(crate) struct LoadOutcome {
	pub(crate) result: Result<(), String>,
	/// The attempt ended with `loading` still published and nothing
	/// resident (it was retired by newer settings after vacating the
	/// slot): unless someone reconciles the slot, the app waits forever
	/// on a load nobody is running.
	pub(crate) abandoned: bool,
}

/// The LLM "already loaded" rule: the same model AND built with the
/// window the current settings resolve to - a ctx-only save must
/// rebuild the engine.
pub(super) fn llm_engine_unchanged(
	engine_model_id: &str,
	built_ctx: u32,
	trained_ctx: Option<u32>,
	wanted_model_id: &str,
	requested_ctx: u32,
) -> bool {
	engine_model_id == wanted_model_id
		&& built_ctx == crate::llm::effective_ctx_for(requested_ctx, trained_ctx)
}

/// Says that `wanted` did not load and `kept` goes on answering.
fn failed_switch_message(wanted: &str, kept: &str, reason: &str) -> String {
	if kept == wanted {
		format!(
			"could not reload {wanted} with the new settings - it keeps running as before{reason}"
		)
	} else {
		format!("could not load {wanted} - {kept} is still active{reason}")
	}
}

/// The model-load progress observer llama.cpp calls with 0..=1: aborts
/// the load (returns false) once `cancel` is set, and otherwise records
/// the progress in the shared loading status and emits it - at whole
/// percent steps, and only while that status still describes this
/// model's load. The status keeps its model id, so a page that seeds
/// itself from the runtime status mid-load sees the same thing the
/// events carry.
pub(super) fn llm_progress_callback(
	status: Arc<std::sync::Mutex<EngineStatus>>,
	cancel: Arc<std::sync::atomic::AtomicBool>,
	emit: Option<crate::models::loader::LlmStatusEmitter>,
	model_id: &'static str,
) -> impl FnMut(f32) -> bool + Send + 'static {
	let mut last_percent: Option<u32> = None;
	move |progress: f32| -> bool {
		if cancel.load(Ordering::Relaxed) {
			return false;
		}
		let progress = progress.clamp(0.0, 1.0);
		let percent = (progress * 100.0) as u32;
		if last_percent == Some(percent) {
			return true;
		}
		last_percent = Some(percent);
		let snapshot = {
			let mut s = lock(&status);
			if s.state == EngineState::Loading && s.model_id.as_deref() == Some(model_id) {
				s.progress = Some(progress);
				Some(s.clone())
			} else {
				None
			}
		};
		if let (Some(emit), Some(snapshot)) = (emit.as_ref(), snapshot) {
			emit(&snapshot);
		}
		true
	}
}

impl AppState {
	/// Load the given LLM model file into the runtime. Blocking; call from a
	/// background thread.
	///
	/// In-flight generations are drained first (bounded): the previously
	/// loaded engine is dropped only after they finish and before the new
	/// file is mmap'd, so peak memory stays at one model - a generation
	/// that is still running when the wait expires aborts the switch with
	/// an error and the current engine stays. If the new file fails to
	/// load, the load is cancelled or the file was deleted mid-load, the
	/// previous engine is loaded back from disk at the window it had, so
	/// a failed switch never leaves the app without a working LLM.
	///
	/// Err means the switch did NOT happen (a busy load, a live
	/// generation, a cancel, or the new model failed and could not be
	/// rolled back to); callers must not persist the new model as active
	/// on Err.
	pub fn load_llm(&self, app: &AppHandle, spec: &ModelSpec) -> Result<(), String> {
		// An explicit activation acts on the newest committed settings at
		// the moment it starts; a save changing the LLM's routing while
		// it loads makes this load stale under the slot claim, so it
		// aborts rather than install an engine the newer decision
		// superseded.
		let generation = self.ai_settings_generation.load(Ordering::SeqCst);
		self.load_llm_events(&crate::AppStatusEvents(app), spec, generation)
	}

	/// [`Self::load_llm`] over an injectable event sink, decided at the
	/// given settings generation (how the loader and the post-download
	/// auto-load pass their captured generation).
	pub(crate) fn load_llm_events(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
	) -> Result<(), String> {
		let Some(outcome) = self.load_llm_once(events, spec, generation, None) else {
			return Err(SLOT_BUSY.into());
		};
		self.settle_abandoned_load(events, ModelKind::Llm, outcome.abandoned);
		self.emit_llm_status_events(events);
		outcome.result
	}

	/// One claimed LLM load attempt, without the abandoned-load
	/// reconciliation [`Self::load_llm_events`] adds. None when another
	/// load holds the slot. `window` is the context window to build the
	/// engine at instead of the one in the settings.
	pub(crate) fn load_llm_once(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
		window: Option<u32>,
	) -> Option<LoadOutcome> {
		// One load at a time: a second activate while the first is running
		// would mmap two multi-GB models simultaneously. Refuse instead of
		// silently ignoring, so callers can't persist a divergent active
		// model while a different load is in flight. The claim is a drop
		// guard: a panic in the load must not leave the slot busy for the
		// rest of the session.
		let Some(claim) = EngineSlotClaim::try_acquire(&self.llm_loading) else {
			log::warn!(
				"llm load already in progress; refusing request for {}",
				spec.id
			);
			return None;
		};
		// A cancel belongs to the load it was pressed for. One that
		// arrived when no load was running (or during a rollback, which
		// does not consume it) must not abort this unrelated load.
		self.llm_load_cancel.store(false, Ordering::Relaxed);
		let result = self.load_llm_claimed(events, spec, generation, window);
		let abandoned = lock(&self.llm_status).state == EngineState::Loading
			&& LlmSlot(self).installed().is_none();
		drop(claim);
		Some(LoadOutcome { result, abandoned })
	}

	/// A load that was retired by newer settings after it had already
	/// vacated the slot leaves `loading` published with nothing loading.
	/// The newer decision usually brings its own loader, but not every
	/// writer does - so the load that made the mess reconciles the slot
	/// to the current settings before reporting back.
	pub(super) fn settle_abandoned_load(
		&self,
		events: &dyn crate::StatusEvents,
		kind: ModelKind,
		mut abandoned: bool,
	) {
		let mut attempts = 0;
		while abandoned && attempts < MAX_SETTLE_ATTEMPTS {
			attempts += 1;
			log::info!(
				"a {kind:?} load ended with nothing resident; reconciling the slot to the current settings"
			);
			crate::models::loader::reconcile_slot_to_current(self, events, kind);
			abandoned = self.slot_abandoned(kind);
		}
	}

	/// True when `kind`'s slot reports `loading` while nothing is
	/// resident and no load holds the slot.
	pub(super) fn slot_abandoned(&self, kind: ModelKind) -> bool {
		match kind {
			ModelKind::Llm => {
				!self.llm_loading.load(Ordering::SeqCst)
					&& lock(&self.llm_status).state == EngineState::Loading
					&& LlmSlot(self).installed().is_none()
			}
			ModelKind::Stt => {
				!self.stt_loading.load(Ordering::SeqCst)
					&& lock(&self.stt_status).state == EngineState::Loading
					&& SttSlot(self).installed().is_none()
			}
		}
	}

	fn load_llm_claimed(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
		window: Option<u32>,
	) -> Result<(), String> {
		// The LLM's routing changed since this load was decided (a save,
		// an activation): refuse under the claim, before any status
		// change or engine work, so the newer decision's loader owns the
		// outcome. This is the re-verification that closes the loader's
		// release-and-reacquire interval. A commit that did not touch
		// the LLM (a speech-model activation, a secret) does not count.
		if self.llm_settings_stale(generation) {
			log::info!(
				"llm load of {0} skipped: newer settings were committed",
				spec.id
			);
			return Err(STALE_LOAD.into());
		}
		// The window the engine about to be replaced was built at: a
		// rollback restores exactly that engine, not the window of the
		// settings whose load just failed.
		let previous_ctx = LlmSlot(self).installed().map(|engine| engine.built_ctx());
		let requested_ctx = || window.unwrap_or_else(|| self.ai_settings().llm_ctx_tokens);
		let rebuilt = self.take_idle_llm(spec.id, requested_ctx());
		let result = self.swap_engine(
			events,
			spec,
			&self.llm_status,
			crate::notify_llm,
			&LlmSlot(self),
			|engine| engine.model_id.as_str(),
			|engine| {
				llm_engine_unchanged(
					engine.model_id.as_str(),
					engine.built_ctx(),
					engine.trained_ctx(),
					spec.id,
					requested_ctx(),
				)
			},
			|| {
				// The llama backend is initialized once and kept for the
				// process lifetime; engines come and go on top of it.
				// Initialized outside the runtime lock (async tasks poll
				// that lock while they wait for an engine); the slot
				// claim already makes this the only LLM load.
				if lock(&self.runtime).backend.is_none() {
					let backend = llama_cpp_2::llama_backend::LlamaBackend::init()
						.map_err(|e| format!("failed to init llama backend: {e}"))?;
					lock(&self.runtime).backend = Some(Arc::new(backend));
				}
				Ok(())
			},
			|path| {
				let backend = lock(&self.runtime)
					.backend
					.clone()
					.ok_or_else(|| "llama backend missing".to_string())?;
				// The requested window comes from the CURRENT settings: a
				// save that landed while an older plan was loading still
				// builds the newest window (and the fresh() check retires
				// the stale outcome before it installs).
				//
				// The progress callback publishes loading progress and
				// aborts the load when cancel_model_load set the flag
				// (llama.cpp then fails the load, which rolls back). It
				// must be 'static, so it shares the status and the cancel
				// flag through Arc clones.
				let on_progress = llm_progress_callback(
					Arc::clone(&self.llm_status),
					Arc::clone(&self.llm_load_cancel),
					events.llm_status_emitter(),
					spec.id,
				);
				let result = LocalLlm::load_with_progress(
					backend,
					path,
					spec.id,
					requested_ctx(),
					Some(Box::new(on_progress)),
				);
				if self.llm_load_cancel.swap(false, Ordering::Relaxed) {
					return Err(LOAD_CANCELLED.into());
				}
				result
			},
			|prev| self.reload_llm(prev, previous_ctx),
			LLM_ROLLBACK_ON_SAME,
			true,
			|| !self.llm_settings_stale(generation),
			GENERATION_DRAIN_WAIT,
		);
		// a cancelled wake says nothing about the engine: idle as before
		if rebuilt.is_some() && result == Err(LOAD_CANCELLED.into()) {
			*lock(&self.idle_llm) = rebuilt;
		}
		result
	}

	#[allow(clippy::too_many_arguments)]
	pub(super) fn swap_engine<E>(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		status: &std::sync::Mutex<EngineStatus>,
		notify: fn(&EngineStatus, &dyn crate::StatusEvents),
		slot: &dyn EngineSlot<E>,
		model_id_of: fn(&E) -> &str,
		unchanged: impl Fn(&E) -> bool,
		prepare: impl FnOnce() -> Result<(), String>,
		load: impl Fn(&Path) -> Result<E, String>,
		rollback: impl Fn(&ModelSpec) -> Result<(), String>,
		rollback_on_same: bool,
		missing_when_vanished: bool,
		fresh: impl Fn() -> bool,
		generation_drain_wait: std::time::Duration,
	) -> Result<(), String> {
		// The wanted engine is already resident under this claim: nothing
		// to load - e.g. a same-model activation or a save that changed
		// nothing about routing must not reload a working engine (or
		// blip its status through loading). The predicate decides what
		// "already wanted" means per engine kind (see `unchanged` above)
		// - for the LLM that includes the context window, so a ctx-only
		// save rebuilds.
		let resident = slot.installed();
		if resident.as_ref().is_some_and(|engine| unchanged(engine)) {
			// The status may describe something else than this engine
			// being ready: another engine that stood in front of it (the
			// Apple Speech plan), or the "could not load X" notice of an
			// earlier failed switch. The request that asked for this
			// engine is answered, so say so - when another engine still
			// transcribes, the loader re-publishes that afterwards.
			let wanted = EngineStatus::ready(Some(spec.id));
			let differs = {
				let mut s = lock(status);
				let differs = *s != wanted;
				*s = wanted.clone();
				differs
			};
			if differs {
				notify(&wanted, events);
			}
			return Ok(());
		}
		// The swap vacates memory a live LLM generation still maps: drain
		// `active_generations` first (bounded - a generation that refuses
		// to finish aborts the switch). Before any status change, so a
		// timeout leaves the resident engine, its ready status and the UI
		// untouched. Only when there IS a resident engine: the counter
		// also holds generations on the external endpoint and ones still
		// waiting for this very load, and with an empty slot there is
		// nothing to protect - waiting on them would only stall (or
		// deadlock against) the load they wait for. The STT swap passes
		// a zero wait: transcriptions do not hold this counter.
		if generation_drain_wait > std::time::Duration::ZERO && resident.is_some() {
			self.wait_for_generations(generation_drain_wait)?;
		}
		let was_resident = resident.is_some();
		drop(resident);
		// The model an idle unload took out of the slot: `ready`, but not
		// resident. It is still the one to fall back to, without loading
		// it now - the next message does that.
		let idle_model: Option<&'static ModelSpec> = {
			let mut s = lock(status);
			let idle = (!was_resident && s.state == EngineState::Ready)
				.then(|| s.model_id.as_deref())
				.flatten()
				.and_then(|id| find_model(id, spec.kind));
			*s = EngineStatus::loading(spec.id);
			idle
		};
		notify(&lock(status).clone(), events);

		// App-managed copy first; fall back to a file already present in
		// the user's HuggingFace hub cache (no app copy to create).
		let path = self
			.resolve_model_file(spec)
			.unwrap_or_else(|| self.model_path(spec));
		let prev_spec: Option<ModelSpec> = slot
			.installed()
			.as_ref()
			.map(|engine| model_id_of(engine).to_string())
			.and_then(|id| find_model(&id, spec.kind))
			.cloned();

		// Engine-specific setup (llama backend init), then drop the
		// previous engine so peak memory stays at one model.
		let result = (|| -> Result<E, String> {
			// on disk until the native code has returned, so a load that
			// ends the process is not repeated on every launch
			let _running = self.load_guard.enter(spec.kind, spec.id);
			prepare()?;
			slot.vacate();
			load(&path)
		})();
		// Why the load failed, kept for the status and the returned Err:
		// the person sees the reason (and the fix), not just that it
		// failed.
		let mut load_error: Option<String> = None;
		let loaded = match result {
			Ok(engine) => Some(engine),
			Err(e) => {
				// A file with the right name but the wrong size fails
				// with a cryptic decoder error: name it for what it is
				// so the fix (delete it or re-download) is obvious. A
				// cancel is not about the file at all.
				let mismatched = e != LOAD_CANCELLED
					&& std::fs::metadata(&path)
						.map(|m| m.len() != spec.size_bytes)
						.unwrap_or(false);
				let e = if mismatched {
					format!(
						"the copy in {} does not match the pinned model; delete it or re-download",
						path.display()
					)
				} else {
					e
				};
				log::error!("{} load failed: {e}", spec.id);
				load_error = Some(e);
				None
			}
		};

		// Re-check under the claim (held since before the engine work),
		// immediately before installing, publishing or rolling back: a
		// settings save that committed while the file loaded makes this
		// whole outcome obsolete. Install nothing, publish nothing, do
		// not touch rollback - the newer decision owns the outcome (and
		// the load wrapper reconciles the slot if nobody else does).
		if !fresh() {
			log::info!(
				"{} finished loading after newer settings were saved; installing nothing",
				spec.id
			);
			return Err(STALE_LOAD.into());
		}

		// Install the new engine, or roll back to the previous one.
		let had_loaded = loaded.is_some();
		let install = loaded.filter(|_| path.is_file());
		match install {
			Some(engine) => {
				slot.install(Arc::new(engine));
				let mut s = lock(status);
				*s = EngineStatus::ready(Some(spec.id));
				Ok(())
			}
			None => {
				let vanished = had_loaded;
				if vanished {
					// The engine built fine but the model file vanished
					// while loading; don't resurrect a deleted model.
					log::warn!("{} was deleted while loading; not activating it", spec.id);
				}
				let cancelled = load_error.as_deref() == Some(LOAD_CANCELLED);
				let reason = load_error
					.as_deref()
					.map(|e| format!(" ({e})"))
					.unwrap_or_default();
				if let Some(idle) = idle_model {
					if cancelled {
						*lock(status) = EngineStatus::ready(Some(idle.id));
						return Err(LOAD_CANCELLED.into());
					}
					// The unloaded engine still answers the next message,
					// unless this load was the attempt to bring it back
					// (see `take_idle_llm`).
					let survives = idle.id != spec.id
						|| lock(&self.idle_llm)
							.as_ref()
							.is_some_and(|left| left.model_id == spec.id);
					if survives {
						let message = failed_switch_message(spec.id, idle.id, &reason);
						*lock(status) =
							EngineStatus::new(EngineState::Ready, Some(idle.id), Some(&message));
						return Err(message);
					}
				}
				if let Some(prev) = rollback_candidate(prev_spec, spec, rollback_on_same) {
					let restored = {
						let _running = self.load_guard.enter(prev.kind, prev.id);
						rollback(&prev)
					};
					match restored {
						Ok(()) => {
							log::warn!(
								"switch to {} failed; previous model {} is active again",
								spec.id,
								prev.id
							);
							if cancelled {
								// The person asked for exactly this:
								// the previous engine, and no error.
								*lock(status) = EngineStatus::ready(Some(prev.id));
								return Err(LOAD_CANCELLED.into());
							}
							let message = failed_switch_message(spec.id, prev.id, &reason);
							let mut s = lock(status);
							*s = EngineStatus::new(
								EngineState::Ready,
								Some(prev.id),
								Some(&message),
							);
							return Err(message);
						}
						Err(rollback_err) => {
							log::error!("rollback to {} failed: {rollback_err}", prev.id);
						}
					}
				}
				let mut s = lock(status);
				if vanished && missing_when_vanished {
					*s = EngineStatus::missing();
					return Err(format!("{} was deleted while loading", spec.id));
				}
				let message = load_error.unwrap_or_else(|| "model failed to load".to_string());
				*s = EngineStatus::error(Some(spec.id), &message);
				Err(message)
			}
		}
	}

	/// Best-effort reload of a previously working model (rollback path).
	/// `previous_ctx` is the window the engine being restored was built
	/// at: requesting it again rebuilds the engine that worked, where the
	/// current settings' window may be the very thing that just failed.
	fn reload_llm(&self, spec: &ModelSpec, previous_ctx: Option<u32>) -> Result<(), String> {
		let path = self
			.resolve_model_file(spec)
			.ok_or_else(|| format!("model file for {} is gone", spec.id))?;
		let backend = lock(&self.runtime)
			.backend
			.clone()
			.ok_or_else(|| "llama backend missing".to_string())?;
		let requested_ctx = previous_ctx.unwrap_or_else(|| self.ai_settings().llm_ctx_tokens);
		let engine = LocalLlm::load(backend, &path, spec.id, requested_ctx)?;
		LlmSlot(self).install(Arc::new(engine));
		Ok(())
	}

	/// Load the given whisper model file. Blocking; call from a background
	/// thread. Same staging/rollback contract as [`Self::load_llm`],
	/// including the at-entry settings generation.
	pub fn load_stt(&self, app: &AppHandle, spec: &ModelSpec) -> Result<(), String> {
		let generation = self.ai_settings_generation.load(Ordering::SeqCst);
		self.load_stt_events(&crate::AppStatusEvents(app), spec, generation)
	}

	/// [`Self::load_stt`] over an injectable event sink, decided at the
	/// given settings generation.
	pub(crate) fn load_stt_events(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
	) -> Result<(), String> {
		let Some(outcome) = self.load_stt_once(events, spec, generation) else {
			return Err(SLOT_BUSY.into());
		};
		self.settle_abandoned_load(events, ModelKind::Stt, outcome.abandoned);
		self.emit_stt_status_events(events);
		outcome.result
	}

	/// One claimed speech-model load attempt (see
	/// [`Self::load_llm_once`]). None when another load holds the slot.
	pub(crate) fn load_stt_once(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
	) -> Option<LoadOutcome> {
		let Some(claim) = EngineSlotClaim::try_acquire(&self.stt_loading) else {
			log::warn!(
				"stt load already in progress; refusing request for {}",
				spec.id
			);
			return None;
		};
		let result = self.load_stt_claimed(events, spec, generation);
		let abandoned = lock(&self.stt_status).state == EngineState::Loading
			&& SttSlot(self).installed().is_none();
		drop(claim);
		Some(LoadOutcome { result, abandoned })
	}

	fn load_stt_claimed(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		generation: u64,
	) -> Result<(), String> {
		// Same under-the-claim re-verification as the llm path above.
		if self.stt_settings_stale(generation) {
			log::info!(
				"stt load of {0} skipped: newer settings were committed",
				spec.id
			);
			return Err(STALE_LOAD.into());
		}
		self.swap_engine(
			events,
			spec,
			&self.stt_status,
			crate::notify_stt,
			&SttSlot(self),
			|engine| engine.model_id.as_str(),
			// whisper has no ctx-shaped setting: same model id = done
			|engine| engine.model_id.as_str() == spec.id,
			|| Ok(()),
			|path| self.open_stt_engine(spec, path),
			|prev| {
				let prev_path = self
					.resolve_model_file(prev)
					.ok_or_else(|| format!("model file for {} is gone", prev.id))?;
				let engine = self.open_stt_engine(prev, &prev_path)?;
				SttSlot(self).install(Arc::new(engine));
				Ok(())
			},
			STT_ROLLBACK_ON_SAME,
			false,
			|| !self.stt_settings_stale(generation),
			std::time::Duration::ZERO,
		)
	}

	/// Wait for in-flight LLM generations to finish, bounded by
	/// `max_wait`. Err means one is still running: the caller must abort
	/// the switch and leave the current engine resident. Blocking; same
	/// poll/abort shape as `EngineSlotClaim::acquire`.
	fn wait_for_generations(&self, max_wait: std::time::Duration) -> Result<(), String> {
		let deadline = std::time::Instant::now() + max_wait;
		loop {
			if self.active_generations.load(Ordering::SeqCst) == 0 {
				return Ok(());
			}
			if std::time::Instant::now() >= deadline {
				log::warn!(
					"a generation is still running after {max_wait:?}; aborting the model switch"
				);
				return Err(GENERATION_BUSY.into());
			}
			std::thread::sleep(SLOT_POLL);
		}
	}

	/// Open a speech model on the engine its catalog entry names: a
	/// whisper.cpp ggml file directly, a Parakeet ONNX model from the
	/// folder holding all of its files (see [`AppState::model_dir_for`]).
	fn open_stt_engine(&self, spec: &ModelSpec, path: &Path) -> Result<SttEngine, String> {
		match spec.stt_backend() {
			crate::models::SttBackend::Whisper => SttEngine::load(path, spec.id),
			crate::models::SttBackend::Parakeet => {
				let dir = self
					.model_dir_for(spec, path)
					.ok_or_else(|| format!("{} is incomplete: re-download it", spec.label))?;
				SttEngine::load_parakeet(&dir, spec.id)
			}
		}
	}

	/// The production delete entry: [`Self::delete_model_exclusive`]
	/// against the real runtime slots and statuses for `spec`'s kind,
	/// with the download guard (`blocked`) and the file deletion
	/// (`delete_files`) injected by the caller - models_cmd owns the
	/// download bookkeeping and the hub-cache candidate list.
	pub(crate) fn delete_model_kind_events(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		blocked: &dyn Fn() -> Option<&'static str>,
		delete_files: &dyn Fn() -> Result<bool, String>,
		slot_wait: std::time::Duration,
	) -> Result<(), String> {
		match spec.kind {
			ModelKind::Llm => self.delete_model_exclusive(
				events,
				spec,
				&self.llm_status,
				crate::notify_llm,
				&LlmSlot(self),
				|engine| engine.model_id.as_str(),
				blocked,
				delete_files,
				slot_wait,
			),
			ModelKind::Stt => self.delete_model_exclusive(
				events,
				spec,
				&self.stt_status,
				crate::notify_stt,
				&SttSlot(self),
				|engine| engine.model_id.as_str(),
				blocked,
				delete_files,
				slot_wait,
			),
		}
	}

	#[allow(clippy::too_many_arguments)]
	pub(crate) fn delete_model_exclusive<E>(
		&self,
		events: &dyn crate::StatusEvents,
		spec: &ModelSpec,
		status: &std::sync::Mutex<EngineStatus>,
		notify: fn(&EngineStatus, &dyn crate::StatusEvents),
		slot: &dyn EngineSlot<E>,
		model_id_of: fn(&E) -> &str,
		blocked: &dyn Fn() -> Option<&'static str>,
		delete_files: &dyn Fn() -> Result<bool, String>,
		slot_wait: std::time::Duration,
	) -> Result<(), String> {
		// One exclusive operation on the model's engine slot: loads take
		// the same claim, so a load/activate can neither start
		// mid-delete nor be raced by one. A timed-out acquire ABORTS
		// with a busy error and mutates nothing (the holder keeps its
		// slot) - never proceed unclaimed.
		let flag = match spec.kind {
			ModelKind::Llm => &self.llm_loading,
			ModelKind::Stt => &self.stt_loading,
		};
		let Some(_claim) = EngineSlotClaim::acquire(flag, slot_wait) else {
			return Err("model is currently loading - try again in a moment".into());
		};
		// Guards re-checked UNDER the claim: a download may have
		// registered while this delete waited out an in-flight load.
		if let Some(reason) = blocked() {
			return Err(reason.into());
		}
		// Unload BEFORE deleting the files: a loaded engine mmaps the
		// model, and on Windows an open mapping makes remove_file fail.
		// Active inference keeps its Arc references: on POSIX the
		// unlink of a mapped file succeeds; a platform that refuses
		// reports the removal error below - never swallowed.
		let was_resident =
			slot.installed().as_ref().map(|engine| model_id_of(engine)) == Some(spec.id);
		if was_resident {
			slot.vacate();
		}
		let outcome = delete_files();
		// The published status may name a different engine than the one
		// just unloaded: in Auto mode Apple Speech transcribes and the
		// local model is only its resident fallback. Deleting the
		// fallback does not take that engine away, so its status stays.
		// A `ready` for this very model ends either way: the LLM is also
		// ready while an idle unload has it out of the slot.
		let (names_another_engine, reported_ready) = {
			let s = lock(status);
			let names_this = s.model_id.as_deref() == Some(spec.id);
			(
				s.model_id.is_some() && !names_this,
				names_this && s.state == EngineState::Ready,
			)
		};
		if (was_resident && !names_another_engine) || reported_ready {
			// The slot is empty now: publish BEFORE any Err return, and
			// never leave a ready status behind for an engine this
			// operation just unloaded.
			let published = match &outcome {
				Ok(_) => EngineStatus::missing(),
				Err(e) => EngineStatus::error(Some(spec.id), e),
			};
			*lock(status) = published;
			notify(&lock(status).clone(), events);
		}
		match outcome {
			Ok(true) => Ok(()),
			Ok(false) => Err("model file not found".into()),
			Err(e) => Err(e),
		}
	}
}
