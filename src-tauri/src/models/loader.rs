//! Model-load planning and reconciliation: what loads or unloads at
//! startup and after settings changes, and the status-event sink the
//! load flow publishes through. Split out of lib.rs with its tests.

use tauri::{AppHandle, Emitter, Manager};

use crate::models;
use crate::models::load_guard::Marker;
use crate::models::{find_model, AiSettings, AppState, EngineSlotClaim, ModelKind, StartupLoad};

/// Delivery of engine-status events. Production emits Tauri events to
/// the webview; tests record or drop them, so the load/reconcile flow
/// is exercisable without an app handle.
pub(crate) trait StatusEvents {
	fn llm_status(&self, status: &super::EngineStatus);
	fn stt_status(&self, status: &super::EngineStatus);
	/// An owned (`'static`) llm-status emitter for the model-load
	/// progress callback, which outlives this borrow; None when the sink
	/// has no event channel (tests).
	fn llm_status_emitter(&self) -> Option<LlmStatusEmitter> {
		None
	}
}

/// An owned llm-status emitter (see [`StatusEvents::llm_status_emitter`]).
pub(crate) type LlmStatusEmitter = std::sync::Arc<dyn Fn(&super::EngineStatus) + Send + Sync>;

/// Production event sink: the app's Tauri channels.
pub(crate) struct AppStatusEvents<'a>(pub &'a AppHandle);

impl StatusEvents for AppStatusEvents<'_> {
	fn llm_status(&self, status: &super::EngineStatus) {
		if let Err(e) = self.0.emit("llm-status", status) {
			log::warn!("failed to emit llm-status: {e}");
		}
	}
	fn llm_status_emitter(&self) -> Option<LlmStatusEmitter> {
		let app = self.0.clone();
		Some(std::sync::Arc::new(move |status: &super::EngineStatus| {
			if let Err(e) = app.emit("llm-status", status) {
				log::warn!("failed to emit llm-status progress: {e}");
			}
		}))
	}
	fn stt_status(&self, status: &super::EngineStatus) {
		if let Err(e) = self.0.emit("stt-status", status) {
			log::warn!("failed to emit stt-status: {e}");
		}
	}
}

/// Status delivery for one engine kind, as a plain fn so the generic
/// swap flow can take it as a parameter.
pub(crate) fn notify_llm(status: &super::EngineStatus, events: &dyn StatusEvents) {
	events.llm_status(status);
}

pub(crate) fn notify_stt(status: &super::EngineStatus, events: &dyn StatusEvents) {
	events.stt_status(status);
}

/// Load active models at startup / after settings changes. Heavy loading
/// happens on a background thread so the UI starts instantly.
/// `generation` is the settings generation `settings` was captured at,
/// so this run can tell newer committed settings from its own snapshot.
pub(crate) fn spawn_model_loader(app: AppHandle, settings: AiSettings, generation: u64) {
	std::thread::spawn(move || run_model_loader(&app, &settings, generation, &Marker::default()));
}

/// Watch for the local LLM sitting unused and unload it (see
/// `state/idle.rs`); the next message loads it again.
pub(crate) fn spawn_idle_unloader(app: AppHandle) {
	const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
	std::thread::spawn(move || loop {
		std::thread::sleep(CHECK_EVERY);
		let Some(state) = app.try_state::<AppState>() else {
			return;
		};
		// a window that cannot be asked counts as open: the longer wait
		let visible = app
			.get_webview_window("main")
			.is_none_or(|window| window.is_visible().unwrap_or(true));
		if state.unload_idle_llm(models::unload_after(visible)) {
			log::info!("unloaded the idle language model; the next message loads it again");
		}
	});
}

/// Startup path: migrate legacy app-dir downloads into the hub cache
/// first (hash-verified, so a corrupt file never poisons a
/// content-addressed store), then load. Ordered so the loader never
/// mmaps a file the migration is about to move. Blocking. The slots
/// named in `held` are left as they are.
pub(crate) fn run_startup_loads(
	app: &AppHandle,
	settings: &AiSettings,
	generation: u64,
	held: &Marker,
) {
	if let Some(state) = app.try_state::<AppState>() {
		super::migrate_legacy_models(&state.models_dir(), &super::primary_hub_cache());
	}
	run_model_loader(app, settings, generation, held);
}

/// Publish what the startup plan is about to do with each slot, before
/// any slow work: `loading` for an engine that will be loaded, and the
/// statuses the plan decides without a load (the external endpoints,
/// Apple Speech). Both statuses start as `missing`, which until this ran
/// would read as "nothing is downloaded". A slot something else already
/// claimed is left alone, and so is one named in `held`.
pub(crate) fn publish_startup_plan(
	state: &AppState,
	events: &dyn StatusEvents,
	settings: &AiSettings,
	generation: u64,
	apple_available: bool,
	held: &Marker,
) {
	let plan = plan_model_load(settings, apple_available, |spec| {
		state.is_model_downloaded(spec)
	});
	let llm = match plan.llm {
		_ if held.llm.is_some() => None,
		LlmPlan::Load(id) => Some(super::EngineStatus::loading(id)),
		LlmPlan::External => Some(super::EngineStatus::external()),
		LlmPlan::Missing => None,
	};
	if let (Some(status), Some(_claim)) = (llm, EngineSlotClaim::try_acquire(&state.llm_loading)) {
		if !state.llm_settings_stale(generation) {
			if status.state == models::EngineState::Loading {
				*state
					.startup_llm_load
					.lock()
					.unwrap_or_else(|e| e.into_inner()) = StartupLoad::Announced(generation);
			}
			*state.llm_status.lock().unwrap_or_else(|e| e.into_inner()) = status;
			state.emit_llm_status_events(events);
		}
	}
	let stt = match (plan.whisper, plan.stt_status) {
		_ if held.stt.is_some() => None,
		// decided without the local engine
		(_, Some(decided @ (SttStatusPlan::External | SttStatusPlan::AppleReady))) => {
			Some(stt_status_for(decided))
		}
		(WhisperPlan::Load(id), _) => Some(super::EngineStatus::loading(id)),
		_ => None,
	};
	if let (Some(status), Some(_claim)) = (stt, EngineSlotClaim::try_acquire(&state.stt_loading)) {
		if !state.stt_settings_stale(generation) {
			*state.stt_status.lock().unwrap_or_else(|e| e.into_inner()) = status;
			state.emit_stt_status_events(events);
		}
	}
}

/// What the model loader does with the whisper slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhisperPlan {
	/// load this (downloaded) catalog model
	Load(&'static str),
	/// unknown or not-downloaded model: unload whatever is resident and
	/// report "missing", so the runtime matches the reported status
	Missing,
	/// whisper is not needed at all: free its memory, status untouched
	Unload,
}

/// The STT status the loader reports after handling the whisper slot,
/// when something other than whisper's own load decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SttStatusPlan {
	/// the external endpoint transcribes
	External,
	/// Apple Speech transcribes
	AppleReady,
	/// explicit Apple on a system without it: whisper stands in, and the
	/// status says why
	AppleUnsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LlmPlan {
	External,
	Load(&'static str),
	Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoadPlan {
	pub(crate) whisper: WhisperPlan,
	pub(crate) stt_status: Option<SttStatusPlan>,
	pub(crate) llm: LlmPlan,
}

/// The loader's whole decision, pure: which engines to load or unload
/// and which status to report, given the settings, whether Apple Speech
/// exists here, and which catalog models are downloaded.
pub(crate) fn plan_model_load(
	settings: &AiSettings,
	apple_available: bool,
	downloaded: impl Fn(&models::ModelSpec) -> bool,
) -> LoadPlan {
	use models::SpeechEngine;
	let whisper_model = match find_model(&settings.stt_model, ModelKind::Stt) {
		Some(spec) if downloaded(spec) => WhisperPlan::Load(spec.id),
		_ => WhisperPlan::Missing,
	};
	// STT: the external endpoint when switched on; otherwise the engine setting picks
	// Apple Speech (macOS 26+, zero downloads) or local whisper.
	let (whisper, stt_status) = if settings.uses_external_stt() {
		(WhisperPlan::Unload, Some(SttStatusPlan::External))
	} else if settings.stt_engine == SpeechEngine::Apple && !apple_available {
		(whisper_model, Some(SttStatusPlan::AppleUnsupported))
	} else {
		match settings.stt_engine.effective_with(apple_available) {
			// auto: keep a downloaded whisper hot as the fallback behind
			// the Apple engine; explicit apple: free whisper's memory
			SpeechEngine::Apple if settings.stt_engine == SpeechEngine::Auto => {
				(whisper_model, Some(SttStatusPlan::AppleReady))
			}
			SpeechEngine::Apple => (WhisperPlan::Unload, Some(SttStatusPlan::AppleReady)),
			// whisper (effective_with never reports Auto)
			_ => (whisper_model, None),
		}
	};
	// LLM: load the local model unless external mode is active.
	let llm = if settings.uses_external_llm() {
		LlmPlan::External
	} else {
		match find_model(&settings.llm_model, ModelKind::Llm) {
			Some(spec) if downloaded(spec) => LlmPlan::Load(spec.id),
			_ => LlmPlan::Missing,
		}
	};
	LoadPlan {
		whisper,
		stt_status,
		llm,
	}
}

fn run_model_loader(app: &AppHandle, settings: &AiSettings, generation: u64, held: &Marker) {
	let Some(state) = app.try_state::<AppState>() else {
		return;
	};
	let events = AppStatusEvents(app);
	let stt_load = |spec: &models::ModelSpec| state.load_stt_events(&events, spec, generation);
	let llm_load = |spec: &models::ModelSpec| state.load_llm_events(&events, spec, generation);
	reconcile_model_state(
		&state,
		&events,
		settings,
		generation,
		SLOT_WAIT,
		crate::apple::speech_available(),
		held,
		&stt_load,
		&llm_load,
	);
}

/// Wait this long for an in-flight engine load before giving up on
/// reconciling that slot in this run.
pub(super) const SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// How often the loader retries an LLM switch that was refused because
/// a generation was still running. Each refusal has already waited out
/// the drain bound (a minute), so this is about half an hour: the save
/// that asked for the switch has long reported success, and nothing
/// else would apply it once the generation ends.
const LLM_BUSY_RETRIES: u32 = 30;

/// Shown on the ready status while a committed model change waits for a
/// running reply.
const LLM_CHANGE_PENDING: &str = "the model change will apply when the current reply finishes";
/// Shown when that wait ran out.
const LLM_CHANGE_NOT_APPLIED: &str =
	"the model change was not applied because a reply was still running - save the setting again";

/// The notice on the speech status when Apple Speech was chosen on a
/// system without it and the local model stands in.
const APPLE_UNSUPPORTED_NOTICE: &str =
	"Apple Speech requires macOS 26+ - using the local speech model instead";

/// Bring the runtime in line with `settings` captured at `generation`:
/// the one publication path for both engine slots. A slot whose routing
/// changed in a newer commit is stale: its arm installs nothing and
/// publishes nothing (the other slot's arm still runs - a speech-model
/// change does not retire the LLM's share of this run); a slot that
/// stays busy past `slot_wait` aborts this run's arm for it rather than
/// mutating unclaimed. The arm of a slot named in `held` does not run.
///
/// `stt_load`/`llm_load` perform the claimed engine loads (the test
/// seam; production uses [`AppState::load_stt_events`]/
/// [`AppState::load_llm_events`], which claim the slot themselves and
/// re-verify the generation under that claim, closing the interval
/// between this run releasing its claim and the load reacquiring it).
#[allow(clippy::too_many_arguments)]
fn reconcile_model_state(
	state: &AppState,
	events: &dyn StatusEvents,
	settings: &AiSettings,
	generation: u64,
	slot_wait: std::time::Duration,
	apple_available: bool,
	held: &Marker,
	stt_load: &dyn Fn(&models::ModelSpec) -> Result<(), String>,
	llm_load: &dyn Fn(&models::ModelSpec) -> Result<(), String>,
) {
	// Stale for both slots before any work: newer committed saves exist
	// and their own loaders own the outcome.
	if state.stt_settings_stale(generation) && state.llm_settings_stale(generation) {
		return;
	}
	let plan = plan_model_load(settings, apple_available, |spec| {
		state.is_model_downloaded(spec)
	});
	// The catalog scan above is file-system work; each arm re-checks its
	// own slot's staleness before and under its claim.
	if held.stt.is_none() {
		reconcile_whisper_slot(state, events, &plan, generation, slot_wait, stt_load);
	}
	if held.llm.is_none() {
		reconcile_llm_slot(state, events, &plan, generation, slot_wait, llm_load);
	}
}

/// Reconcile one slot to the settings as they are right now. For a load
/// that was retired by newer settings after it vacated its slot (see
/// `LoadOutcome::abandoned`): whatever superseded it may not have
/// started a loader of its own.
pub(crate) fn reconcile_slot_to_current(
	state: &AppState,
	events: &dyn StatusEvents,
	kind: ModelKind,
) {
	// generation first: settings read after it can only be newer, which
	// the staleness checks then catch
	let generation = state
		.ai_settings_generation
		.load(std::sync::atomic::Ordering::SeqCst);
	let settings = state.ai_settings();
	let plan = plan_model_load(&settings, crate::apple::speech_available(), |spec| {
		state.is_model_downloaded(spec)
	});
	const BUSY: &str = "a model is already loading - try again in a moment";
	match kind {
		ModelKind::Llm => {
			let load = |spec: &models::ModelSpec| match state
				.load_llm_once(events, spec, generation, None)
			{
				Some(outcome) => outcome.result,
				None => Err(BUSY.into()),
			};
			reconcile_llm_slot(state, events, &plan, generation, SLOT_WAIT, &load);
		}
		ModelKind::Stt => {
			let load =
				|spec: &models::ModelSpec| match state.load_stt_once(events, spec, generation) {
					Some(outcome) => outcome.result,
					None => Err(BUSY.into()),
				};
			reconcile_whisper_slot(state, events, &plan, generation, SLOT_WAIT, &load);
		}
	}
	// the single load attempts used here leave announcing their outcome
	// to the caller (an unannounced one reads as "loading" forever)
	match kind {
		ModelKind::Llm => state.emit_llm_status_events(events),
		ModelKind::Stt => state.emit_stt_status_events(events),
	}
}

/// The published status for a plan decided by something other than
/// whisper's own load (the external endpoint or the Apple Speech
/// setting). `AppleUnsupported` here is the case with NO local model to
/// stand in: speech-to-text really does not work, so it is an error.
/// With a model loaded, [`reconcile_whisper_slot`] reports that model
/// as ready and carries the notice as its text.
fn stt_status_for(plan: SttStatusPlan) -> super::EngineStatus {
	match plan {
		SttStatusPlan::External => super::EngineStatus::external(),
		SttStatusPlan::AppleReady => super::EngineStatus::ready(Some("apple-speech")),
		SttStatusPlan::AppleUnsupported => super::EngineStatus::error(
			Some("apple-speech"),
			"Apple Speech requires macOS 26+ and no local speech model is downloaded",
		),
	}
}

/// Set a slot's status and emit it.
fn publish_stt(state: &AppState, events: &dyn StatusEvents, status: super::EngineStatus) {
	*state.stt_status.lock().unwrap_or_else(|e| e.into_inner()) = status;
	state.emit_stt_status_events(events);
}

/// The whisper slot's share of one reconciliation run.
fn reconcile_whisper_slot(
	state: &AppState,
	events: &dyn StatusEvents,
	plan: &LoadPlan,
	generation: u64,
	slot_wait: std::time::Duration,
	stt_load: &dyn Fn(&models::ModelSpec) -> Result<(), String>,
) {
	if state.stt_settings_stale(generation) {
		return;
	}
	match plan.whisper {
		WhisperPlan::Load(id) => {
			// Wait out any in-flight load of this slot, then hand the
			// slot to the load path itself: it re-claims and re-verifies
			// the generation under that claim, so nothing can slip
			// through the release-and-reacquire handoff below.
			match EngineSlotClaim::acquire(&state.stt_loading, slot_wait) {
				Some(claim) => {
					if !state.stt_settings_stale(generation) {
						claim.release();
						let mut loaded = false;
						if let Some(spec) = find_model(id, ModelKind::Stt) {
							match stt_load(spec) {
								Ok(()) => loaded = true,
								Err(e) => log::error!("startup STT load failed: {e}"),
							}
						}
						// The load path leaves the slot reporting the
						// local model itself: ready, or its load error.
						// When something else decides what the person
						// can rely on, re-publish that under a fresh
						// claim, so a settings save that landed mid-load
						// still wins:
						// - Apple Speech transcribes (auto mode) and the
						//   local model is only its fallback: ready,
						//   whether or not the fallback loaded;
						// - Apple was chosen where it does not exist and
						//   the local model stands in: that model is
						//   ready, with the notice saying why (an error
						//   state would block the microphone although
						//   transcription works). If it failed to load,
						//   its own error stays.
						let republish = match plan.stt_status {
							Some(SttStatusPlan::AppleReady) => {
								Some(stt_status_for(SttStatusPlan::AppleReady))
							}
							Some(SttStatusPlan::AppleUnsupported) if loaded => {
								Some(super::EngineStatus::new(
									models::EngineState::Ready,
									Some(id),
									Some(APPLE_UNSUPPORTED_NOTICE),
								))
							}
							Some(SttStatusPlan::External) if loaded => {
								Some(stt_status_for(SttStatusPlan::External))
							}
							_ => None,
						};
						if let Some(status) = republish {
							match EngineSlotClaim::acquire(&state.stt_loading, slot_wait) {
								Some(_claim) => {
									if !state.stt_settings_stale(generation) {
										publish_stt(state, events, status);
									}
								}
								None => log::warn!(
									"stt slot still busy after {slot_wait:?}; keeping the whisper load's status"
								),
							}
						}
					}
				}
				None => {
					log::warn!(
						"stt slot still busy after {slot_wait:?}; aborting this run's whisper reconciliation"
					);
				}
			}
		}
		WhisperPlan::Missing | WhisperPlan::Unload => {
			// Hold the slot while unloading: an unload racing a running
			// load would be undone when that load installs its engine,
			// contradicting the reported status. A wedged holder aborts
			// this arm instead of authorizing an unclaimed mutation.
			match EngineSlotClaim::acquire(&state.stt_loading, slot_wait) {
				Some(_claim) => {
					// Re-check under the claim: a newer run may have
					// committed while this one waited for the slot.
					if !state.stt_settings_stale(generation) {
						// taken under the runtime lock, freed after it
						let unloaded = state
							.runtime
							.lock()
							.unwrap_or_else(|e| e.into_inner())
							.stt
							.take();
						drop(unloaded);
						if plan.whisper == WhisperPlan::Missing {
							publish_stt(state, events, super::EngineStatus::missing());
						}
						if let Some(status) = plan.stt_status {
							publish_stt(state, events, stt_status_for(status));
						}
					}
				}
				None => {
					log::warn!(
						"stt slot still busy after {slot_wait:?}; aborting this run's whisper reconciliation"
					);
				}
			}
		}
	}
}

/// Put `notice` on the LLM's ready status (the resident engine keeps
/// working; the text says a committed change is still pending). Only
/// when the slot is free and still current - never over a load's own
/// status.
fn publish_llm_notice(state: &AppState, events: &dyn StatusEvents, generation: u64, notice: &str) {
	let Some(_claim) = EngineSlotClaim::try_acquire(&state.llm_loading) else {
		return;
	};
	if state.llm_settings_stale(generation) {
		return;
	}
	{
		let mut status = state.llm_status.lock().unwrap_or_else(|e| e.into_inner());
		if status.state != models::EngineState::Ready {
			return;
		}
		status.error = Some(notice.to_string());
	}
	state.emit_llm_status_events(events);
}

/// The LLM slot's share of one reconciliation run.
fn reconcile_llm_slot(
	state: &AppState,
	events: &dyn StatusEvents,
	plan: &LoadPlan,
	generation: u64,
	slot_wait: std::time::Duration,
	llm_load: &dyn Fn(&models::ModelSpec) -> Result<(), String>,
) {
	if state.llm_settings_stale(generation) {
		return;
	}
	match plan.llm {
		LlmPlan::Load(id) => {
			let Some(spec) = find_model(id, ModelKind::Llm) else {
				return;
			};
			let mut busy_refusals = 0;
			loop {
				// Same handoff as the whisper slot above: wait out any
				// in-flight load, then the load path re-claims and
				// re-verifies under its own claim.
				let Some(claim) = EngineSlotClaim::acquire(&state.llm_loading, slot_wait) else {
					log::warn!(
						"llm slot still busy after {slot_wait:?}; aborting this run's llm reconciliation"
					);
					return;
				};
				if state.llm_settings_stale(generation) {
					return;
				}
				if !state.begin_announced_llm_load(generation) {
					log::info!("not loading {id}: cancelled before the load began");
					return;
				}
				claim.release();
				match llm_load(spec) {
					Ok(()) => return,
					// A generation was still using the resident engine
					// when the drain wait ran out. The settings this run
					// applies are committed and the save reported
					// success, so giving up here would silently keep the
					// old engine: try again (each attempt waits out the
					// drain bound itself) while this run is current.
					Err(e) if e == models::GENERATION_BUSY => {
						busy_refusals += 1;
						if busy_refusals > LLM_BUSY_RETRIES {
							log::error!(
								"LLM load of {id} gave up: a generation was still running after {busy_refusals} attempts"
							);
							publish_llm_notice(state, events, generation, LLM_CHANGE_NOT_APPLIED);
							return;
						}
						if busy_refusals == 1 {
							publish_llm_notice(state, events, generation, LLM_CHANGE_PENDING);
						}
						log::warn!(
							"LLM load of {id} is waiting for a running generation; retrying"
						);
					}
					Err(e) => {
						log::error!("startup LLM load failed: {e}");
						return;
					}
				}
			}
		}
		LlmPlan::External | LlmPlan::Missing => {
			match EngineSlotClaim::acquire(&state.llm_loading, slot_wait) {
				Some(_claim) => {
					if !state.llm_settings_stale(generation) {
						// taken under the runtime lock, freed after it
						let unloaded = state
							.runtime
							.lock()
							.unwrap_or_else(|e| e.into_inner())
							.llm
							.take();
						drop(unloaded);
						*state.llm_status.lock().unwrap_or_else(|e| e.into_inner()) =
							if plan.llm == LlmPlan::External {
								super::EngineStatus::external()
							} else {
								super::EngineStatus::missing()
							};
						state.emit_llm_status_events(events);
					}
				}
				None => {
					log::warn!(
						"llm slot still busy after {slot_wait:?}; aborting this run's llm reconciliation"
					);
				}
			}
		}
	}
}

#[cfg(test)]
mod loader_plan_tests {
	use super::{plan_model_load, LlmPlan, LoadPlan, SttStatusPlan, WhisperPlan};
	use crate::models::{AiSettings, LlmMode, SpeechEngine, SttMode};

	fn settings(engine: SpeechEngine) -> (AiSettings, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		let mut s = AiSettings::load(&db);
		s.stt_engine = engine;
		s.stt_model = "whisper-small-en".into();
		s.llm_model = "gemma-4-E4B".into();
		s.llm_mode = LlmMode::Local;
		s.stt_mode = SttMode::Local;
		s.ext_stt_base_url = String::new();
		(s, dir)
	}

	const ALL: fn(&crate::models::ModelSpec) -> bool = |_| true;
	const NONE: fn(&crate::models::ModelSpec) -> bool = |_| false;

	#[test]
	fn whisper_mode_loads_downloaded_models_and_reports_missing_ones() {
		let (s, _d) = settings(SpeechEngine::Whisper);
		assert_eq!(
			plan_model_load(&s, true, ALL),
			LoadPlan {
				whisper: WhisperPlan::Load("whisper-small-en"),
				stt_status: None,
				llm: LlmPlan::Load("gemma-4-E4B"),
			}
		);
		let plan = plan_model_load(&s, true, NONE);
		assert_eq!(plan.whisper, WhisperPlan::Missing);
		assert_eq!(plan.llm, LlmPlan::Missing);
		// an unknown (hand-edited) id is missing too, never a stale engine
		let (mut s, _d) = settings(SpeechEngine::Whisper);
		s.stt_model = "whisper-gone".into();
		s.llm_model = "llm-gone".into();
		let plan = plan_model_load(&s, true, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Missing);
		assert_eq!(plan.llm, LlmPlan::Missing);
	}

	#[test]
	fn external_endpoints_unload_the_local_engines() {
		let (mut s, _d) = settings(SpeechEngine::Auto);
		s.ext_stt_base_url = "http://localhost:9000".into();
		s.stt_mode = SttMode::External;
		s.llm_mode = LlmMode::External;
		assert_eq!(
			plan_model_load(&s, true, ALL),
			LoadPlan {
				whisper: WhisperPlan::Unload,
				stt_status: Some(SttStatusPlan::External),
				llm: LlmPlan::External,
			}
		);
	}

	#[test]
	fn a_saved_stt_url_does_not_route_stt_externally_in_local_mode() {
		let (mut s, _d) = settings(SpeechEngine::Whisper);
		s.ext_stt_base_url = "http://localhost:9000".into();
		s.stt_mode = SttMode::Local;
		let plan = plan_model_load(&s, true, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Load("whisper-small-en"));
		assert_eq!(plan.stt_status, None);
	}

	#[test]
	fn apple_speech_keeps_whisper_only_as_the_auto_fallback() {
		// auto + Apple available: Apple transcribes, whisper stays hot
		let (s, _d) = settings(SpeechEngine::Auto);
		let plan = plan_model_load(&s, true, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Load("whisper-small-en"));
		assert_eq!(plan.stt_status, Some(SttStatusPlan::AppleReady));
		// explicit apple: whisper is freed, not loaded
		let (s, _d) = settings(SpeechEngine::Apple);
		let plan = plan_model_load(&s, true, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Unload);
		assert_eq!(plan.stt_status, Some(SttStatusPlan::AppleReady));
		// auto without Apple Speech is plain whisper
		let (s, _d) = settings(SpeechEngine::Auto);
		let plan = plan_model_load(&s, false, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Load("whisper-small-en"));
		assert_eq!(plan.stt_status, None);
	}

	#[test]
	fn explicit_apple_without_apple_speech_falls_back_and_says_why() {
		let (s, _d) = settings(SpeechEngine::Apple);
		let plan = plan_model_load(&s, false, ALL);
		assert_eq!(plan.whisper, WhisperPlan::Load("whisper-small-en"));
		assert_eq!(plan.stt_status, Some(SttStatusPlan::AppleUnsupported));
		let plan = plan_model_load(&s, false, NONE);
		assert_eq!(plan.whisper, WhisperPlan::Missing);
		assert_eq!(plan.stt_status, Some(SttStatusPlan::AppleUnsupported));
	}
}

#[cfg(test)]
mod loader_reconcile_tests {
	use super::{reconcile_model_state, StatusEvents};
	use crate::models::load_guard::Marker;
	use crate::models::{self, AiSettings, AppState, LlmMode, ModelKind, SpeechEngine, SttMode};
	use std::sync::{Arc, Mutex};
	use std::time::Duration;

	/// The slot wait for tests: long enough to observe a real wait,
	/// short enough that a wedged slot aborts quickly.
	const SHORT_WAIT: Duration = Duration::from_millis(200);

	/// Records every published status event, tagged by engine kind.
	struct RecordingEvents(Mutex<Vec<String>>);

	impl RecordingEvents {
		fn new() -> Arc<Self> {
			Arc::new(Self(Mutex::new(Vec::new())))
		}
		fn snapshot(&self) -> Vec<String> {
			self.0.lock().unwrap().clone()
		}
	}

	impl StatusEvents for RecordingEvents {
		fn llm_status(&self, status: &crate::models::EngineStatus) {
			self.0
				.lock()
				.unwrap()
				.push(format!("llm:{:?}:{:?}", status.state, status.model_id));
		}
		fn stt_status(&self, status: &crate::models::EngineStatus) {
			self.0
				.lock()
				.unwrap()
				.push(format!("stt:{:?}:{:?}", status.state, status.model_id));
		}
	}

	/// Stand-in for the claimed engine load: records each requested
	/// model and leaves statuses untouched, so tests observe exactly
	/// what the reconciliation itself publishes.
	#[derive(Default)]
	struct LoadRecorder {
		requests: Mutex<Vec<String>>,
	}

	impl LoadRecorder {
		fn record(&self, spec: &models::ModelSpec) -> Result<(), String> {
			self.requests.lock().unwrap().push(spec.id.to_string());
			Ok(())
		}
		fn requests(&self) -> Vec<String> {
			self.requests.lock().unwrap().clone()
		}
	}

	fn loader_state(name: &str) -> (Arc<AppState>, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("models dir");
		let db = crate::db::Db::open(&dir.path().join(format!("{name}.db"))).expect("db");
		(Arc::new(AppState::new(db, dir.path().to_path_buf())), dir)
	}

	/// A downloaded catalog model is a stub file in the models dir:
	/// `is_model_downloaded` only checks existence.
	fn mark_downloaded(state: &AppState, id: &str, kind: ModelKind) {
		let spec = crate::models::find_model(id, kind).expect("catalog model");
		std::fs::write(state.model_path(spec), b"stub").expect("write stub model file");
	}

	/// Local-routing settings naming the given models.
	fn local_settings(state: &AppState, stt: &str, llm: &str) -> AiSettings {
		let mut s = state.ai_settings();
		s.stt_engine = SpeechEngine::Whisper;
		s.stt_mode = SttMode::Local;
		s.stt_model = stt.into();
		s.llm_mode = LlmMode::Local;
		s.llm_model = llm.into();
		s.ext_stt_base_url = String::new();
		s
	}

	fn external_settings(state: &AppState) -> AiSettings {
		let mut s = state.ai_settings();
		s.stt_mode = SttMode::External;
		s.ext_stt_base_url = "http://localhost:9000".into();
		s.llm_mode = LlmMode::External;
		s.ext_llm_base_url = "http://localhost:9001".into();
		s
	}

	#[test]
	fn a_stale_run_loads_nothing_and_publishes_nothing() {
		let (state, _dir) = loader_state("stale-run");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		// this run was decided at generation 0 from local settings...
		let captured = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		// ...then the user saved external routing (generation 1) before
		// the run got any further
		state
			.mutate_ai_settings(|s| {
				s.stt_mode = SttMode::External;
				s.ext_stt_base_url = "http://localhost:9000".into();
				s.llm_mode = LlmMode::External;
				s.ext_llm_base_url = "http://localhost:9001".into();
				Ok(())
			})
			.expect("save external settings");

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			0,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		assert!(
			stt_loads.requests().is_empty() && llm_loads.requests().is_empty(),
			"a stale run must start no engine loads (stt: {:?}, llm: {:?})",
			stt_loads.requests(),
			llm_loads.requests()
		);
		assert!(
			events.snapshot().is_empty(),
			"a stale run must publish no status: {:?}",
			events.snapshot()
		);
	}

	#[test]
	fn aba_model_changes_end_on_the_newest_choice_without_stale_work() {
		let (state, _dir) = loader_state("aba");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "whisper-tiny-en", ModelKind::Stt);
		let a = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		let b = local_settings(&state, "whisper-tiny-en", "gemma-4-E4B");

		// three saves commit in order A, B, A; the loaders only run
		// after the newest save, so the first two runs are stale
		let generations: Vec<u64> = ["whisper-small-en", "whisper-tiny-en", "whisper-small-en"]
			.iter()
			.map(|id| {
				state
					.mutate_ai_settings(|s| {
						s.stt_model = id.to_string();
						Ok(())
					})
					.expect("commit")
					.1
			})
			.collect();

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		for (captured, generation) in [
			(&a, generations[0]),
			(&b, generations[1]),
			(&a, generations[2]),
		] {
			let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
			let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
			reconcile_model_state(
				&state,
				&*events,
				captured,
				generation,
				SHORT_WAIT,
				false,
				&Marker::default(),
				&stt_runner,
				&llm_runner,
			);
		}

		assert_eq!(
			stt_loads.requests(),
			vec!["whisper-small-en".to_string()],
			"only the newest run may load; the stale A and B runs must not"
		);
		// gemma was never downloaded: the newest run plans Missing for
		// the LLM, so no LLM load starts either
		assert!(
			llm_loads.requests().is_empty(),
			"{:?}",
			llm_loads.requests()
		);
	}

	#[test]
	fn a_stalled_slot_timeout_aborts_instead_of_mutating_unclaimed() {
		let (state, _dir) = loader_state("stalled");
		let captured = external_settings(&state);
		// wedged in-flight loads hold both slots
		state
			.stt_loading
			.store(true, std::sync::atomic::Ordering::SeqCst);
		state
			.llm_loading
			.store(true, std::sync::atomic::Ordering::SeqCst);
		// the currently working engines are reported ready
		*state.stt_status.lock().unwrap() =
			crate::models::EngineStatus::ready(Some("whisper-small-en"));
		*state.llm_status.lock().unwrap() = crate::models::EngineStatus::ready(Some("gemma-4-E4B"));

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			0,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		// a timed-out run must leave every observable exactly as it was
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("whisper-small-en")),
			"a stalled slot must not authorize an unclaimed status change"
		);
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("gemma-4-E4B")),
			"a stalled slot must not authorize an unclaimed status change"
		);
		assert!(state.stt_loading.load(std::sync::atomic::Ordering::SeqCst));
		assert!(state.llm_loading.load(std::sync::atomic::Ordering::SeqCst));
		assert!(stt_loads.requests().is_empty() && llm_loads.requests().is_empty());
		assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());
	}

	#[test]
	fn a_secret_only_save_publications_stay_silent_on_ready_engines() {
		// A save that changed nothing about routing (here: only a
		// secret) must not make the loader publish anything itself: its
		// plans are loads of already-working engines, and the
		// already-resident skip is proven at the swap level.
		let (state, _dir) = loader_state("secret-only");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Whisper;
				s.stt_mode = SttMode::Local;
				s.stt_model = "whisper-small-en".into();
				s.llm_mode = LlmMode::Local;
				s.llm_model = "gemma-4-E4B".into();
				Ok(())
			})
			.expect("commit local routing");
		// ...then the user saves ONLY a secret
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.hf_token = "fake-test-token".into();
				Ok(())
			})
			.expect("secret-only save");
		assert_eq!(captured.hf_token, "fake-test-token");
		// the engines this run reconciles toward are already loaded and
		// ready - what the previous run left behind
		*state.stt_status.lock().unwrap() =
			crate::models::EngineStatus::ready(Some("whisper-small-en"));
		*state.llm_status.lock().unwrap() = crate::models::EngineStatus::ready(Some("gemma-4-E4B"));

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("whisper-small-en")),
			"a same-plan run must not republish or disturb the ready engine"
		);
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("gemma-4-E4B")),
			"a same-plan run must not republish or disturb the ready engine"
		);
		assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());
	}

	#[test]
	fn startup_reconciliation_plans_from_committed_settings() {
		// A previous session committed external STT routing; a cold
		// restart must reconcile from exactly those committed settings.
		let dir = tempfile::tempdir().expect("tempdir");
		let db_path = dir.path().join("startup.db");
		{
			let db = crate::db::Db::open(&db_path).expect("db");
			let state = AppState::new(db, dir.path().to_path_buf());
			state
				.mutate_ai_settings(|s| {
					s.stt_mode = SttMode::External;
					s.ext_stt_base_url = "http://localhost:9000".into();
					Ok(())
				})
				.expect("commit external stt");
		}

		let db = crate::db::Db::open(&db_path).expect("reopen db");
		let state = Arc::new(AppState::new(db, dir.path().to_path_buf()));
		let committed = AiSettings::load(&state.db);
		// the startup capture: nothing has mutated the fresh state yet
		let generation = state
			.ai_settings_generation
			.load(std::sync::atomic::Ordering::SeqCst);

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&committed,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		// committed external STT: published as external, no whisper load
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::external()
		);
		// the LLM was never downloaded: the committed default reports missing
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::missing()
		);
		assert!(stt_loads.requests().is_empty() && llm_loads.requests().is_empty());
		assert_eq!(
			events.snapshot(),
			vec![
				"stt:External:None".to_string(),
				"llm:Missing:None".to_string(),
			]
		);
	}

	#[test]
	fn auto_apple_with_a_whisper_fallback_reports_apple_as_the_engine() {
		// macOS 26 default: Auto + Apple Speech available + whisper
		// downloaded as the fallback. The whisper load leaves the slot
		// reporting whisper; the run must publish Apple Speech as what
		// actually transcribes.
		let (state, _dir) = loader_state("auto-apple");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Auto;
				s.stt_model = "whisper-small-en".into();
				Ok(())
			})
			.expect("commit auto engine");

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			true,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		assert_eq!(stt_loads.requests(), vec!["whisper-small-en".to_string()]);
		let stt_events: Vec<String> = events
			.snapshot()
			.into_iter()
			.filter(|e| e.starts_with("stt:"))
			.collect();
		assert_eq!(
			stt_events.last().map(String::as_str),
			Some("stt:Ready:Some(\"apple-speech\")"),
			"the last published STT status must say Apple Speech transcribes: {stt_events:?}"
		);
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("apple-speech"))
		);
	}

	#[test]
	fn explicit_apple_on_an_old_macos_reports_the_stand_in_model_ready_with_a_notice() {
		// explicit Apple Speech on a system without it: the local model
		// stands in and transcription works, so the status is READY (an
		// error state blocks the microphone) and its text says why
		// another engine than the chosen one is running.
		let (state, _dir) = loader_state("apple-unsupported");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Apple;
				s.stt_mode = SttMode::Local;
				s.stt_model = "whisper-small-en".into();
				s.ext_stt_base_url = String::new();
				Ok(())
			})
			.expect("commit apple engine");

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);

		assert_eq!(stt_loads.requests(), vec!["whisper-small-en".to_string()]);
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::new(
				crate::models::EngineState::Ready,
				Some("whisper-small-en"),
				Some(super::APPLE_UNSUPPORTED_NOTICE),
			)
		);
		assert!(
			events
				.snapshot()
				.iter()
				.any(|e| e == "stt:Ready:Some(\"whisper-small-en\")"),
			"{:?}",
			events.snapshot()
		);
	}

	#[test]
	fn explicit_apple_on_an_old_macos_without_a_local_model_is_an_error() {
		let (state, _dir) = loader_state("apple-unsupported-none");
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Apple;
				s.stt_mode = SttMode::Local;
				s.stt_model = "whisper-small-en".into();
				s.ext_stt_base_url = String::new();
				Ok(())
			})
			.expect("commit apple engine");
		let events = RecordingEvents::new();
		let never = |_: &models::ModelSpec| -> Result<(), String> { panic!("nothing to load") };
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&never,
			&never,
		);
		let status = state.stt_status.lock().unwrap().clone();
		assert_eq!(status.state, crate::models::EngineState::Error);
		assert_eq!(status.model_id.as_deref(), Some("apple-speech"));
	}

	/// A claimed load that fails the way the real one does: it leaves
	/// the model's own error status behind.
	fn failing_stt_load(state: &AppState, spec: &models::ModelSpec) -> Result<(), String> {
		*state.stt_status.lock().unwrap() =
			crate::models::EngineStatus::error(Some(spec.id), "corrupt file");
		Err("corrupt file".into())
	}

	#[test]
	fn a_failed_fallback_load_does_not_mark_apple_speech_as_broken() {
		// Auto + Apple Speech: Apple transcribes, the local model is only
		// the fallback. Its load failing must not leave the speech status
		// on error (which blocks the microphone).
		let (state, _dir) = loader_state("auto-apple-fallback-fails");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Auto;
				s.stt_model = "whisper-small-en".into();
				Ok(())
			})
			.expect("commit auto engine");
		let events = RecordingEvents::new();
		let stt_runner = |spec: &models::ModelSpec| failing_stt_load(&state, spec);
		let llm_runner = |_: &models::ModelSpec| Ok(());
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			true,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("apple-speech"))
		);
	}

	#[test]
	fn a_failed_load_of_the_transcribing_model_keeps_its_error() {
		// whisper IS the engine here: its load error is the truth
		let (state, _dir) = loader_state("whisper-fails");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		for (engine, apple_available) in
			[(SpeechEngine::Whisper, true), (SpeechEngine::Apple, false)]
		{
			let (captured, generation) = state
				.mutate_ai_settings(|s| {
					s.stt_engine = engine;
					s.stt_mode = SttMode::Local;
					s.stt_model = "whisper-small-en".into();
					Ok(())
				})
				.expect("commit engine");
			let events = RecordingEvents::new();
			let stt_runner = |spec: &models::ModelSpec| failing_stt_load(&state, spec);
			let llm_runner = |_: &models::ModelSpec| Ok(());
			reconcile_model_state(
				&state,
				&*events,
				&captured,
				generation,
				SHORT_WAIT,
				apple_available,
				&Marker::default(),
				&stt_runner,
				&llm_runner,
			);
			assert_eq!(
				*state.stt_status.lock().unwrap(),
				crate::models::EngineStatus::error(Some("whisper-small-en"), "corrupt file"),
				"{engine:?}"
			);
		}
	}

	#[test]
	fn a_speech_only_commit_does_not_retire_the_llm_share_of_an_older_run() {
		let (state, _dir) = loader_state("per-kind-stale");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Whisper;
				s.stt_mode = SttMode::Local;
				s.stt_model = "whisper-small-en".into();
				s.llm_mode = LlmMode::Local;
				s.llm_model = "gemma-4-E4B".into();
				Ok(())
			})
			.expect("commit local routing");
		// a speech model is activated before the run gets going
		state
			.mutate_ai_settings(|s| {
				s.stt_model = "whisper-base-en".into();
				Ok(())
			})
			.expect("speech activation");

		let events = RecordingEvents::new();
		let stt_loads = Arc::new(LoadRecorder::default());
		let llm_loads = Arc::new(LoadRecorder::default());
		let stt_runner = |spec: &models::ModelSpec| stt_loads.record(spec);
		let llm_runner = |spec: &models::ModelSpec| llm_loads.record(spec);
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);
		assert!(
			stt_loads.requests().is_empty(),
			"the speech share of the run is stale: {:?}",
			stt_loads.requests()
		);
		assert_eq!(
			llm_loads.requests(),
			vec!["gemma-4-E4B".to_string()],
			"nothing else would load the LLM"
		);
	}

	#[test]
	fn an_llm_switch_refused_for_a_running_generation_is_retried() {
		let (state, _dir) = loader_state("busy-retry");
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::Local;
				s.llm_model = "gemma-4-E4B".into();
				s.llm_ctx_tokens = 65536;
				Ok(())
			})
			.expect("commit");
		// the engine that keeps running meanwhile
		*state.llm_status.lock().unwrap() = crate::models::EngineStatus::ready(Some("gemma-4-E4B"));

		let events = RecordingEvents::new();
		let attempts = Mutex::new(0u32);
		let pending_seen = Mutex::new(None);
		let stt_runner = |_: &models::ModelSpec| Ok(());
		let llm_runner = |spec: &models::ModelSpec| -> Result<(), String> {
			let mut n = attempts.lock().unwrap();
			*n += 1;
			if *n <= 2 {
				return Err(models::GENERATION_BUSY.into());
			}
			// what the UI showed while the change was waiting
			*pending_seen.lock().unwrap() = state.llm_status.lock().unwrap().error.clone();
			// the real load publishes ready without a notice
			*state.llm_status.lock().unwrap() = crate::models::EngineStatus::ready(Some(spec.id));
			Ok(())
		};
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);
		assert_eq!(*attempts.lock().unwrap(), 3, "refused twice, then applied");
		assert_eq!(
			pending_seen.lock().unwrap().as_deref(),
			Some(super::LLM_CHANGE_PENDING),
			"the pending change was visible while it waited"
		);
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("gemma-4-E4B"))
		);
	}

	#[test]
	fn an_llm_switch_that_never_gets_a_free_engine_says_it_was_not_applied() {
		let (state, _dir) = loader_state("busy-give-up");
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let (captured, generation) = state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::Local;
				s.llm_model = "gemma-4-E4B".into();
				Ok(())
			})
			.expect("commit");
		*state.llm_status.lock().unwrap() = crate::models::EngineStatus::ready(Some("gemma-4-E4B"));
		let events = RecordingEvents::new();
		let attempts = Mutex::new(0u32);
		let stt_runner = |_: &models::ModelSpec| Ok(());
		let llm_runner = |_: &models::ModelSpec| -> Result<(), String> {
			*attempts.lock().unwrap() += 1;
			Err(models::GENERATION_BUSY.into())
		};
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);
		assert_eq!(*attempts.lock().unwrap(), super::LLM_BUSY_RETRIES + 1);
		let status = state.llm_status.lock().unwrap().clone();
		assert_eq!(status.state, crate::models::EngineState::Ready);
		assert_eq!(status.error.as_deref(), Some(super::LLM_CHANGE_NOT_APPLIED));
		// other failures are not retried
		let attempts = Mutex::new(0u32);
		let llm_runner = |_: &models::ModelSpec| -> Result<(), String> {
			*attempts.lock().unwrap() += 1;
			Err("corrupt file".into())
		};
		reconcile_model_state(
			&state,
			&*events,
			&captured,
			generation,
			SHORT_WAIT,
			false,
			&Marker::default(),
			&stt_runner,
			&llm_runner,
		);
		assert_eq!(*attempts.lock().unwrap(), 1);
	}

	#[test]
	fn startup_publishes_loading_for_downloaded_models_before_any_slow_work() {
		// both statuses start as "missing"; with models on disk the first
		// thing the startup thread says must be "loading", before the
		// migration and the speech load delay the LLM's own publication
		let (state, _dir) = loader_state("startup-plan");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let settings = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		let events = RecordingEvents::new();
		super::publish_startup_plan(&state, &*events, &settings, 0, false, &Marker::default());
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::loading("gemma-4-E4B")
		);
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::loading("whisper-small-en")
		);
		assert_eq!(
			events.snapshot(),
			vec![
				"llm:Loading:Some(\"gemma-4-E4B\")".to_string(),
				"stt:Loading:Some(\"whisper-small-en\")".to_string(),
			]
		);
		// the claims it took are released again
		assert!(!state.llm_loading.load(std::sync::atomic::Ordering::SeqCst));
		assert!(!state.stt_loading.load(std::sync::atomic::Ordering::SeqCst));

		// Apple Speech needs no load at all: ready right away
		let mut auto = settings.clone();
		auto.stt_engine = SpeechEngine::Auto;
		super::publish_startup_plan(&state, &*events, &auto, 0, true, &Marker::default());
		assert_eq!(
			*state.stt_status.lock().unwrap(),
			crate::models::EngineStatus::ready(Some("apple-speech"))
		);
	}

	#[test]
	fn a_load_cancelled_while_startup_was_still_busy_does_not_begin() {
		let (state, _dir) = loader_state("startup-cancel");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let settings = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		let events = RecordingEvents::new();
		let run = |cancel: bool| {
			super::publish_startup_plan(&state, &*events, &settings, 0, false, &Marker::default());
			let llm_loads = LoadRecorder::default();
			// Cancel is pressed while the speech model loads
			let stt_runner = |_: &models::ModelSpec| {
				assert_eq!(state.cancel_announced_llm_load(&*events), cancel);
				Ok(())
			};
			let idle_runner = |_: &models::ModelSpec| Ok(());
			let stt_load: &dyn Fn(&models::ModelSpec) -> Result<(), String> =
				if cancel { &stt_runner } else { &idle_runner };
			reconcile_model_state(
				&state,
				&*events,
				&settings,
				0,
				SHORT_WAIT,
				false,
				&Marker::default(),
				stt_load,
				&|spec| llm_loads.record(spec),
			);
			llm_loads.requests()
		};
		assert!(run(true).is_empty(), "the cancelled load began anyway");
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::error(Some("gemma-4-E4B"), models::LOAD_CANCELLED)
		);
		assert_eq!(run(false), ["gemma-4-E4B"]);
		// the announcement ended with the load it was for
		assert!(!state.cancel_announced_llm_load(&*events));
	}

	#[test]
	fn a_held_back_model_is_neither_announced_nor_loaded() {
		let (state, _dir) = loader_state("startup-held");
		mark_downloaded(&state, "whisper-small-en", ModelKind::Stt);
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		let settings = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		let events = RecordingEvents::new();
		let held = Marker {
			llm: Some("gemma-4-E4B".into()),
			stt: None,
		};
		super::publish_startup_plan(&state, &*events, &settings, 0, false, &held);
		assert_eq!(
			events.snapshot(),
			["stt:Loading:Some(\"whisper-small-en\")"]
		);
		let (stt_loads, llm_loads) = (LoadRecorder::default(), LoadRecorder::default());
		reconcile_model_state(
			&state,
			&*events,
			&settings,
			0,
			SHORT_WAIT,
			false,
			&held,
			&|spec| stt_loads.record(spec),
			&|spec| llm_loads.record(spec),
		);
		assert_eq!(stt_loads.requests(), ["whisper-small-en"]);
		assert!(llm_loads.requests().is_empty());
	}

	#[test]
	fn startup_leaves_missing_models_and_busy_slots_alone() {
		let (state, _dir) = loader_state("startup-plan-none");
		let settings = local_settings(&state, "whisper-small-en", "gemma-4-E4B");
		let events = RecordingEvents::new();
		// nothing is downloaded: "missing" is already the truth
		super::publish_startup_plan(&state, &*events, &settings, 0, false, &Marker::default());
		assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());
		// a slot something else is loading into is not overwritten
		mark_downloaded(&state, "gemma-4-E4B", ModelKind::Llm);
		state
			.llm_loading
			.store(true, std::sync::atomic::Ordering::SeqCst);
		super::publish_startup_plan(&state, &*events, &settings, 0, false, &Marker::default());
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			crate::models::EngineStatus::missing()
		);
		assert!(state.llm_loading.load(std::sync::atomic::Ordering::SeqCst));
	}
}
