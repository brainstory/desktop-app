use super::{AppState, EngineSlot, EngineState, EngineStatus};
use crate::StatusEvents;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// A stand-in engine: nothing whisper/llama-shaped, just the id (and,
/// for the LLM-shaped tests, the ctx it was built at) the swap flow
/// reads.
struct FakeEngine {
	id: String,
	built_ctx: u32,
}

/// A stand-in engine slot: what swap_engine installs into.
struct FakeSlot(Mutex<Option<Arc<FakeEngine>>>);

impl FakeSlot {
	fn empty() -> Self {
		Self(Mutex::new(None))
	}
	fn with(engine: FakeEngine) -> Self {
		Self(Mutex::new(Some(Arc::new(engine))))
	}
}

/// The trained context the fake "GGUF" reports; the gemma catalog
/// models are trained to 128k+.
const FAKE_TRAINED_CTX: u32 = 131072;

impl EngineSlot<FakeEngine> for FakeSlot {
	fn installed(&self) -> Option<Arc<FakeEngine>> {
		self.0.lock().unwrap().clone()
	}
	fn vacate(&self) {
		*self.0.lock().unwrap() = None;
	}
	fn install(&self, engine: Arc<FakeEngine>) {
		*self.0.lock().unwrap() = Some(engine);
	}
}

struct RecordingEvents(Mutex<Vec<String>>);

impl RecordingEvents {
	fn new() -> Self {
		Self(Mutex::new(Vec::new()))
	}
	fn snapshot(&self) -> Vec<String> {
		self.0.lock().unwrap().clone()
	}
}

impl StatusEvents for RecordingEvents {
	fn llm_status(&self, status: &EngineStatus) {
		self.0
			.lock()
			.unwrap()
			.push(format!("llm:{:?}:{:?}", status.state, status.model_id));
	}
	fn stt_status(&self, status: &EngineStatus) {
		self.0
			.lock()
			.unwrap()
			.push(format!("stt:{:?}:{:?}", status.state, status.model_id));
	}
}

fn temp_state(name: &str) -> (AppState, tempfile::TempDir) {
	let dir = tempfile::tempdir().expect("tempdir");
	std::fs::create_dir_all(dir.path().join("models")).expect("models dir");
	let db = crate::db::Db::open(&dir.path().join(format!("{name}.db"))).expect("db");
	(AppState::new(db, dir.path().to_path_buf()), dir)
}

fn stt_spec(id: &str) -> super::super::catalog::ModelSpec {
	super::super::catalog::find_model(id, super::super::catalog::ModelKind::Stt)
		.expect("catalog model")
		.clone()
}

fn llm_spec(id: &str) -> super::super::catalog::ModelSpec {
	super::super::catalog::find_model(id, super::super::catalog::ModelKind::Llm)
		.expect("catalog model")
		.clone()
}

fn model_id_of(engine: &FakeEngine) -> &str {
	&engine.id
}

#[test]
fn a_fresh_load_installs_and_publishes_ready() {
	let (state, _dir) = temp_state("swap-fresh");
	let spec = stt_spec("whisper-small-en");
	// the install step checks the file still exists on disk
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::missing());
	let events = RecordingEvents::new();

	state
		.swap_engine(
			&events,
			&spec,
			&status,
			crate::notify_stt,
			&slot,
			model_id_of,
			|engine| model_id_of(engine) == spec.id,
			|| Ok(()),
			|_path| {
				Ok(FakeEngine {
					id: spec.id.to_string(),
					built_ctx: 0,
				})
			},
			|_prev| panic!("a successful load never rolls back"),
			true,
			false,
			|| true,
			Duration::ZERO,
		)
		.expect("a fresh load installs");

	assert!(slot.installed().is_some(), "the engine is resident");
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
	// event order: loading first (the wrapper emits the final status)
	assert_eq!(
		events.snapshot(),
		vec![format!("stt:Loading:Some({:?})", spec.id)]
	);
}

#[test]
fn a_load_completing_after_a_newer_save_installs_publishes_and_rolls_back_nothing() {
	let (state, _dir) = temp_state("swap-stale");
	let spec = stt_spec("whisper-small-en");
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let slot = Arc::new(FakeSlot::empty());
	let status = Arc::new(Mutex::new(EngineStatus::missing()));
	let events = Arc::new(RecordingEvents::new());
	let rollbacks = Arc::new(Mutex::new(Vec::<String>::new()));
	let factory_called = Arc::new(AtomicBool::new(false));

	// the settings generation moves while the old plan's engine
	// load is in flight (the barrier inside the factory)
	let current_generation = Arc::new(AtomicU64::new(1));
	let captured_generation = 1u64;
	let (loaded_tx, loaded_rx) = mpsc::channel::<()>();
	let (release_tx, release_rx) = mpsc::channel::<()>();
	let release_rx = Arc::new(Mutex::new(release_rx));
	let state = Arc::new(state);
	let spec_id = spec.id;

	let worker = {
		let state = state.clone();
		let release_rx = release_rx.clone();
		let rollbacks = rollbacks.clone();
		let factory_called = factory_called.clone();
		let current_generation = current_generation.clone();
		let events = events.clone();
		let slot = slot.clone();
		let status = status.clone();
		std::thread::spawn(move || {
			state.swap_engine(
				&*events,
				&spec,
				&status,
				crate::notify_stt,
				&*slot,
				model_id_of,
				|engine| model_id_of(engine) == spec.id,
				|| Ok(()),
				|_path| {
					factory_called.store(true, Ordering::SeqCst);
					loaded_tx.send(()).expect("test alive");
					// the multi-second engine load: the newer save
					// commits before this returns
					release_rx.lock().unwrap().recv().expect("released");
					Ok(FakeEngine {
						id: spec.id.to_string(),
						built_ctx: 0,
					})
				},
				|prev| {
					rollbacks.lock().unwrap().push(prev.id.to_string());
					Ok(())
				},
				true,
				false,
				|| current_generation.load(Ordering::SeqCst) <= captured_generation,
				Duration::ZERO,
			)
		})
	};

	loaded_rx.recv().expect("engine construction started");
	// the user saves newer settings while the old load runs
	current_generation.store(2, Ordering::SeqCst);
	release_tx.send(()).expect("release the old load");

	let result = worker.join().expect("swap thread");
	result.expect_err("a load that finished after a newer save must not activate");
	assert!(factory_called.load(Ordering::SeqCst));
	assert!(
		slot.installed().is_none(),
		"a stale load installs nothing: the newer loader owns the outcome"
	);
	assert!(
		rollbacks.lock().unwrap().is_empty(),
		"a stale load must not touch rollback"
	);
	// the only publication is the loading event from before the
	// save; nothing is published after it
	assert_eq!(
		events.snapshot(),
		vec![format!("stt:Loading:Some({:?})", spec_id)]
	);
	assert_eq!(*status.lock().unwrap(), EngineStatus::loading(spec_id));
}

#[test]
fn an_already_resident_engine_is_not_reloaded() {
	let (state, _dir) = temp_state("swap-resident");
	let spec = stt_spec("whisper-small-en");
	let resident = Arc::new(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: 0,
	});
	let slot = FakeSlot::empty();
	slot.install(resident.clone());
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	let events = RecordingEvents::new();
	let factory_called = AtomicBool::new(false);

	let result = state.swap_engine(
		&events,
		&spec,
		&status,
		crate::notify_stt,
		&slot,
		model_id_of,
		|engine| model_id_of(engine) == spec.id,
		|| Ok(()),
		|_path| {
			factory_called.store(true, Ordering::SeqCst);
			Ok(FakeEngine {
				id: spec.id.to_string(),
				built_ctx: 0,
			})
		},
		|_prev| panic!("no load happens: no rollback"),
		true,
		false,
		|| true,
		Duration::ZERO,
	);

	result.expect("the wanted engine is already there");
	assert!(
		!factory_called.load(Ordering::SeqCst),
		"an already-correct resident engine must not be reloaded"
	);
	assert!(
		Arc::ptr_eq(&slot.installed().expect("engine kept"), &resident),
		"the very same engine instance stays resident"
	);
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
	assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());
}

#[test]
fn a_failed_switch_rolls_back_and_reports_the_previous_model() {
	let (state, _dir) = temp_state("swap-rollback");
	let spec = stt_spec("whisper-small-en");
	let prev = stt_spec("whisper-tiny-en");
	let slot = FakeSlot::with(FakeEngine {
		id: prev.id.to_string(),
		built_ctx: 0,
	});
	let status = Mutex::new(EngineStatus::missing());
	let events = RecordingEvents::new();
	let rollbacks: Mutex<Vec<String>> = Mutex::new(Vec::new());

	let result = state.swap_engine(
		&events,
		&spec,
		&status,
		crate::notify_stt,
		&slot,
		model_id_of,
		|engine| model_id_of(engine) == spec.id,
		|| Ok(()),
		|_path| Err("corrupt file".into()),
		|restore| {
			rollbacks.lock().unwrap().push(restore.id.to_string());
			slot.install(Arc::new(FakeEngine {
				id: restore.id.to_string(),
				built_ctx: 0,
			}));
			Ok(())
		},
		true,
		false,
		|| true,
		Duration::ZERO,
	);

	let err = result.expect_err("the switch failed");
	assert!(
		err.contains("could not load whisper-small-en - whisper-tiny-en is still active"),
		"{err}"
	);
	assert_eq!(*rollbacks.lock().unwrap(), vec![prev.id.to_string()]);
	let after = status.lock().unwrap().clone();
	assert_eq!(after.state, EngineState::Ready);
	assert_eq!(after.model_id.as_deref(), Some(prev.id));
	assert!(
		after
			.error
			.unwrap()
			.contains("whisper-tiny-en is still active"),
		"the status says the previous model is active again"
	);
}

#[test]
fn a_failed_first_load_without_rollback_publishes_error() {
	let (state, _dir) = temp_state("swap-error");
	let spec = stt_spec("whisper-small-en");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::missing());
	let events = RecordingEvents::new();

	let result = state.swap_engine(
		&events,
		&spec,
		&status,
		crate::notify_stt,
		&slot,
		model_id_of,
		|engine| model_id_of(engine) == spec.id,
		|| Ok(()),
		|_path| Err("corrupt file".into()),
		|_prev| panic!("nothing was loaded before: no rollback candidate"),
		true,
		false,
		|| true,
		Duration::ZERO,
	);

	// the reason the load failed is what the person is told, in the
	// returned error and in the published status alike
	let err = result.expect_err("the load failed");
	assert_eq!(err, "corrupt file");
	assert!(slot.installed().is_none());
	assert_eq!(
		*status.lock().unwrap(),
		EngineStatus::error(Some(spec.id), "corrupt file")
	);
}

/// The production LLM already-loaded rule
/// ([`super::loading::llm_engine_unchanged`], the very function the
/// load path calls) fed from the fake engine.
fn llm_unchanged<'a>(
	state: &'a AppState,
	spec_id: &'static str,
) -> impl Fn(&FakeEngine) -> bool + 'a {
	move |engine| {
		super::loading::llm_engine_unchanged(
			engine.id.as_str(),
			engine.built_ctx,
			Some(FAKE_TRAINED_CTX),
			spec_id,
			state.ai_settings().llm_ctx_tokens,
		)
	}
}

#[test]
fn the_llm_already_loaded_rule_needs_the_same_model_and_window() {
	use super::loading::llm_engine_unchanged;
	let default_window = crate::llm::effective_ctx_for(0, Some(FAKE_TRAINED_CTX));
	assert!(llm_engine_unchanged(
		"gemma-4-E4B",
		default_window,
		Some(FAKE_TRAINED_CTX),
		"gemma-4-E4B",
		0
	));
	// another model
	assert!(!llm_engine_unchanged(
		"gemma-4-E2B-qat",
		default_window,
		Some(FAKE_TRAINED_CTX),
		"gemma-4-E4B",
		0
	));
	// the same model at another requested window must rebuild
	assert!(!llm_engine_unchanged(
		"gemma-4-E4B",
		default_window,
		Some(FAKE_TRAINED_CTX),
		"gemma-4-E4B",
		65536
	));
	// a request beyond the trained context resolves to the trained one
	assert!(llm_engine_unchanged(
		"gemma-4-E4B",
		32768,
		Some(32768),
		"gemma-4-E4B",
		65536
	));
}

#[test]
fn a_same_model_load_at_the_same_resolved_ctx_does_not_rebuild() {
	let (state, _dir) = temp_state("swap-ctx-same");
	let spec = llm_spec("gemma-4-E4B");
	// resident engine was built at the default window (requested 0)
	let resident = Arc::new(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: crate::llm::effective_ctx_for(0, Some(FAKE_TRAINED_CTX)),
	});
	let slot = FakeSlot::empty();
	slot.install(resident.clone());
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	let events = RecordingEvents::new();
	let factory_called = AtomicBool::new(false);

	// settings still request the default window: nothing to do
	let result = state.swap_engine(
		&events,
		&spec,
		&status,
		crate::notify_llm,
		&slot,
		model_id_of,
		llm_unchanged(&state, spec.id),
		|| Ok(()),
		|_path| {
			factory_called.store(true, Ordering::SeqCst);
			Ok(FakeEngine {
				id: spec.id.to_string(),
				built_ctx: 0,
			})
		},
		|_prev| panic!("no load happens: no rollback"),
		false,
		true,
		|| true,
		super::loading::GENERATION_DRAIN_WAIT,
	);

	result.expect("the resident engine already matches");
	assert!(
		!factory_called.load(Ordering::SeqCst),
		"a same id + same resolved ctx must not reload the engine"
	);
	assert!(Arc::ptr_eq(
		&slot.installed().expect("engine kept"),
		&resident
	));
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
	assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());
}

#[test]
fn a_ctx_only_save_rebuilds_the_same_model_at_the_new_window() {
	let (state, _dir) = temp_state("swap-ctx-change");
	let spec = llm_spec("gemma-4-E4B");
	// the install step checks the file still exists on disk
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	// the engine currently resident was built at the default window
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: crate::llm::effective_ctx_for(0, Some(FAKE_TRAINED_CTX)),
	});
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	let events = RecordingEvents::new();

	// the user saves ONLY a context-window change; the loader then
	// runs for the same model id
	state
		.mutate_ai_settings(|s| s.apply_updates(&serde_json::json!({ "llmCtxTokens": 65536 })))
		.expect("ctx-only save commits");

	// the requested window each factory invocation was asked to build
	let built_at: Mutex<Vec<u32>> = Mutex::new(Vec::new());
	state
		.swap_engine(
			&events,
			&spec,
			&status,
			crate::notify_llm,
			&slot,
			model_id_of,
			llm_unchanged(&state, spec.id),
			|| Ok(()),
			|_path| {
				// like the production factory, the requested window is
				// read from the CURRENT settings
				let requested = state.ai_settings().llm_ctx_tokens;
				built_at.lock().unwrap().push(requested);
				Ok(FakeEngine {
					id: spec.id.to_string(),
					built_ctx: crate::llm::effective_ctx_for(requested, Some(FAKE_TRAINED_CTX)),
				})
			},
			|_prev| panic!("a successful rebuild never rolls back"),
			false,
			true,
			|| true,
			super::loading::GENERATION_DRAIN_WAIT,
		)
		.expect("the rebuild installs");

	assert_eq!(
		*built_at.lock().unwrap(),
		vec![65536],
		"the factory was asked to build the settings' window"
	);
	assert_eq!(
		slot.installed().expect("rebuilt engine").built_ctx,
		65536,
		"the engine is resident at the new window"
	);
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
}

/// One LLM swap attempt against the fake slot, with the rollback
/// panic-wired so a vacated-then-failed switch cannot pass silently.
fn llm_swap(
	state: &AppState,
	spec: &super::super::catalog::ModelSpec,
	slot: &FakeSlot,
	status: &Mutex<EngineStatus>,
	events: &RecordingEvents,
	drain_wait: Duration,
) -> Result<(), String> {
	state.swap_engine(
		events,
		spec,
		status,
		crate::notify_llm,
		slot,
		model_id_of,
		|engine| model_id_of(engine) == spec.id,
		|| Ok(()),
		|_path| {
			Ok(FakeEngine {
				id: spec.id.to_string(),
				built_ctx: 0,
			})
		},
		|_prev| panic!("neither a refused nor a successful switch rolls back"),
		false,
		true,
		|| true,
		drain_wait,
	)
}

#[test]
fn an_llm_switch_drains_generations_before_vacating() {
	let (state, _dir) = temp_state("swap-generation-drain");
	let spec = llm_spec("gemma-4-E4B");
	// the install step checks the file still exists on disk
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let prev = llm_spec("gemma-4-E2B-qat");
	let slot = FakeSlot::with(FakeEngine {
		id: prev.id.to_string(),
		built_ctx: 0,
	});
	let status = Mutex::new(EngineStatus::ready(Some(prev.id)));
	let events = RecordingEvents::new();

	// a generation is in flight: the switch waits (bounded), then
	// aborts WITHOUT vacating the engine the generation still maps
	state.active_generations.store(1, Ordering::SeqCst);
	let err = llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		&events,
		Duration::from_millis(150),
	)
	.expect_err("the drain wait must abort the switch");
	assert!(err.contains("a generation is still running"), "{err}");
	assert!(
		model_id_of(&slot.installed().expect("engine kept")) == prev.id,
		"the slot was not vacated under a live generation"
	);
	assert_eq!(
		*status.lock().unwrap(),
		EngineStatus::ready(Some(prev.id)),
		"no loading blip: nothing was published"
	);
	assert!(events.snapshot().is_empty(), "{:?}", events.snapshot());

	// the generation ends: the same switch now proceeds
	state.active_generations.store(0, Ordering::SeqCst);
	llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		&events,
		super::loading::GENERATION_DRAIN_WAIT,
	)
	.expect("the switch proceeds once idle");
	assert!(
		model_id_of(&slot.installed().expect("new engine")) == spec.id,
		"the new model is resident"
	);
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
}

#[test]
fn an_empty_slot_loads_without_waiting_for_counted_generations() {
	// the counter also holds generations on the external endpoint and
	// ones waiting for this very load: with nothing resident there is
	// nothing to protect, and waiting would stall the load they need
	let (state, _dir) = temp_state("swap-empty-no-drain");
	let spec = llm_spec("gemma-4-E4B");
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::external());
	let events = RecordingEvents::new();
	state.active_generations.store(1, Ordering::SeqCst);

	let started = std::time::Instant::now();
	llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		&events,
		super::loading::GENERATION_DRAIN_WAIT,
	)
	.expect("an empty slot has nothing to drain for");
	assert!(
		started.elapsed() < Duration::from_secs(5),
		"the load must not wait out the drain bound"
	);
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
}

#[test]
fn an_already_resident_engine_replaces_a_status_that_describes_something_else() {
	// whisper is resident while the status still carries what another
	// plan published (here: the Apple Speech notice). Asking for the
	// resident model must answer "ready", not keep the old status.
	let (state, _dir) = temp_state("swap-resident-status");
	let spec = stt_spec("whisper-small-en");
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: 0,
	});
	for stale in [
		EngineStatus::error(Some("apple-speech"), "Apple Speech requires macOS 26+"),
		EngineStatus::ready(Some("apple-speech")),
		EngineStatus::new(
			EngineState::Ready,
			Some(spec.id),
			Some("could not load whisper-base - whisper-small-en is still active"),
		),
	] {
		let status = Mutex::new(stale);
		let events = RecordingEvents::new();
		state
			.swap_engine(
				&events,
				&spec,
				&status,
				crate::notify_stt,
				&slot,
				model_id_of,
				|engine| model_id_of(engine) == spec.id,
				|| Ok(()),
				|_path| panic!("the resident engine is not reloaded"),
				|_prev| panic!("no load happens: no rollback"),
				true,
				false,
				|| true,
				Duration::ZERO,
			)
			.expect("already resident");
		assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
		assert_eq!(
			events.snapshot(),
			vec![format!("stt:Ready:Some({:?})", spec.id)]
		);
	}
}

/// One LLM-shaped swap whose load fails with `load_error`, over the
/// production rollback policy; the rollback reinstalls a fake engine
/// at `previous_ctx` and records the restored model.
fn failing_llm_swap(
	state: &AppState,
	spec: &super::super::catalog::ModelSpec,
	slot: &FakeSlot,
	status: &Mutex<EngineStatus>,
	load_error: &str,
	restored: &Mutex<Vec<(String, u32)>>,
) -> Result<(), String> {
	let previous_ctx = slot.installed().map(|engine| engine.built_ctx);
	state.swap_engine(
		&RecordingEvents::new(),
		spec,
		status,
		crate::notify_llm,
		slot,
		model_id_of,
		llm_unchanged(state, spec.id),
		|| Ok(()),
		|_path| Err(load_error.to_string()),
		|prev| {
			let ctx = previous_ctx.expect("a rollback implies a previous engine");
			restored.lock().unwrap().push((prev.id.to_string(), ctx));
			slot.install(Arc::new(FakeEngine {
				id: prev.id.to_string(),
				built_ctx: ctx,
			}));
			Ok(())
		},
		super::LLM_ROLLBACK_ON_SAME,
		true,
		|| true,
		Duration::ZERO,
	)
}

#[test]
fn a_cancelled_context_change_keeps_the_working_model() {
	let (state, _dir) = temp_state("swap-ctx-cancel");
	let spec = llm_spec("gemma-4-E4B");
	let default_window = crate::llm::effective_ctx_for(0, Some(FAKE_TRAINED_CTX));
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: default_window,
	});
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	state
		.mutate_ai_settings(|s| s.apply_updates(&serde_json::json!({ "llmCtxTokens": 65536 })))
		.expect("ctx-only save commits");
	let restored = Mutex::new(Vec::new());

	// the person presses Cancel while the same model reloads
	let err = failing_llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		super::loading::LOAD_CANCELLED,
		&restored,
	)
	.expect_err("a cancelled load did not switch");
	assert_eq!(err, super::loading::LOAD_CANCELLED);
	// the engine that worked is back, at the window it had
	assert_eq!(
		*restored.lock().unwrap(),
		vec![(spec.id.to_string(), default_window)]
	);
	assert_eq!(
		slot.installed().expect("engine restored").built_ctx,
		default_window
	);
	// a cancel is what the person asked for: ready, and no error text
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
}

#[test]
fn a_failed_context_change_restores_the_model_and_says_why() {
	let (state, _dir) = temp_state("swap-ctx-fail");
	let spec = llm_spec("gemma-4-E4B");
	let default_window = crate::llm::effective_ctx_for(0, Some(FAKE_TRAINED_CTX));
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: default_window,
	});
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	state
		.mutate_ai_settings(|s| s.apply_updates(&serde_json::json!({ "llmCtxTokens": 131072 })))
		.expect("ctx-only save commits");
	let restored = Mutex::new(Vec::new());

	let err = failing_llm_swap(&state, &spec, &slot, &status, "out of memory", &restored)
		.expect_err("the bigger window did not load");
	assert!(err.contains("keeps running as before"), "{err}");
	assert!(
		err.contains("out of memory"),
		"the reason is carried: {err}"
	);
	assert_eq!(restored.lock().unwrap().len(), 1);
	let after = status.lock().unwrap().clone();
	assert_eq!(after.state, EngineState::Ready);
	assert_eq!(after.model_id.as_deref(), Some(spec.id));
	assert_eq!(after.error.as_deref(), Some(err.as_str()));
}

#[test]
fn a_failed_switch_reports_the_load_error_with_the_rollback() {
	let (state, _dir) = temp_state("swap-rollback-reason");
	let spec = llm_spec("gemma-4-E4B");
	let prev = llm_spec("gemma-4-E2B-qat");
	let slot = FakeSlot::with(FakeEngine {
		id: prev.id.to_string(),
		built_ctx: 8192,
	});
	let status = Mutex::new(EngineStatus::ready(Some(prev.id)));
	let restored = Mutex::new(Vec::new());

	let err = failing_llm_swap(&state, &spec, &slot, &status, "bad magic", &restored)
		.expect_err("the switch failed");
	assert_eq!(
		err,
		"could not load gemma-4-E4B - gemma-4-E2B-qat is still active (bad magic)"
	);
	// the previous engine comes back at the window it was built at
	assert_eq!(*restored.lock().unwrap(), vec![(prev.id.to_string(), 8192)]);
	assert_eq!(status.lock().unwrap().error.as_deref(), Some(err.as_str()));
}

#[test]
fn a_cancelled_first_load_is_reported_as_cancelled_not_as_a_broken_model() {
	let (state, _dir) = temp_state("swap-cancel-first");
	let spec = llm_spec("gemma-4-E4B");
	// a file of the wrong size is on disk: a cancel must still not be
	// blamed on the file
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::missing());
	let restored = Mutex::new(Vec::new());

	let err = failing_llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		super::loading::LOAD_CANCELLED,
		&restored,
	)
	.expect_err("cancelled");
	assert_eq!(err, "model load cancelled");
	assert!(restored.lock().unwrap().is_empty(), "nothing to restore");
	assert_eq!(
		*status.lock().unwrap(),
		EngineStatus::error(Some(spec.id), "model load cancelled")
	);
}

#[test]
fn a_load_failure_on_a_wrong_sized_file_names_the_file_as_the_problem() {
	let (state, _dir) = temp_state("swap-size-mismatch");
	let spec = llm_spec("gemma-4-E4B");
	// a truncated copy under the pinned name
	std::fs::write(state.model_path(&spec), b"truncated").expect("model file");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::missing());
	let restored = Mutex::new(Vec::new());

	let err = failing_llm_swap(
		&state,
		&spec,
		&slot,
		&status,
		"invalid magic characters",
		&restored,
	)
	.expect_err("the truncated file does not load");
	assert!(
		err.contains("does not match the pinned model; delete it or re-download"),
		"{err}"
	);
	assert_eq!(
		status.lock().unwrap().error.as_deref(),
		Some(err.as_str()),
		"the advice reaches the status, not only the log"
	);
}

#[test]
fn a_speech_model_activation_does_not_retire_an_llm_load_in_flight() {
	// The LLM is loading (decided at the current generation) when a
	// speech model is activated: that commit bumps the settings
	// generation but changes nothing the LLM loads from, and nothing
	// would load the LLM again - so the finished load must install.
	let (state, _dir) = temp_state("swap-cross-kind");
	let spec = llm_spec("gemma-4-E4B");
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::missing());
	let events = RecordingEvents::new();
	let generation = state.ai_settings_generation.load(Ordering::SeqCst);

	state
		.swap_engine(
			&events,
			&spec,
			&status,
			crate::notify_llm,
			&slot,
			model_id_of,
			|engine| model_id_of(engine) == spec.id,
			|| Ok(()),
			|_path| {
				// mid-load: the speech activation commits
				let (_, newer) = state
					.mutate_ai_settings(|s| {
						s.stt_model = "whisper-small-en".into();
						Ok(())
					})
					.expect("speech activation commits");
				assert!(newer > generation, "the global generation moved");
				Ok(FakeEngine {
					id: spec.id.to_string(),
					built_ctx: 0,
				})
			},
			|_prev| panic!("a successful load never rolls back"),
			true,
			true,
			|| !state.llm_settings_stale(generation),
			Duration::ZERO,
		)
		.expect("the LLM load is still current");
	assert!(slot.installed().is_some(), "the LLM was installed");
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
	// ...while the same commit does retire speech loads decided before it
	assert!(state.stt_settings_stale(generation));

	// a commit that changes the LLM's own routing retires an LLM load
	let before = state.ai_settings_generation.load(Ordering::SeqCst);
	state
		.mutate_ai_settings(|s| s.apply_updates(&serde_json::json!({ "llmCtxTokens": 32768 })))
		.expect("ctx save commits");
	assert!(state.llm_settings_stale(before));
	assert!(!state.stt_settings_stale(before));
}

#[test]
fn load_progress_is_recorded_in_the_status_with_its_model_id() {
	use std::sync::atomic::AtomicBool;
	let status = Arc::new(Mutex::new(EngineStatus::loading("gemma-4-E4B")));
	let cancel = Arc::new(AtomicBool::new(false));
	let emitted: Arc<Mutex<Vec<EngineStatus>>> = Arc::new(Mutex::new(Vec::new()));
	let sink = emitted.clone();
	let emit: Arc<dyn Fn(&EngineStatus) + Send + Sync> =
		Arc::new(move |s: &EngineStatus| sink.lock().unwrap().push(s.clone()));
	let mut on_progress = super::loading::llm_progress_callback(
		status.clone(),
		cancel.clone(),
		Some(emit),
		"gemma-4-E4B",
	);

	assert!(on_progress(0.25));
	// sub-percent steps are not re-emitted
	assert!(on_progress(0.2501));
	assert!(on_progress(0.5));
	let seen = emitted.lock().unwrap().clone();
	assert_eq!(seen.len(), 2);
	for event in &seen {
		assert_eq!(event.state, EngineState::Loading);
		assert_eq!(
			event.model_id.as_deref(),
			Some("gemma-4-E4B"),
			"a progress event keeps the loading model's id"
		);
	}
	assert_eq!(seen[1].progress, Some(0.5));
	// a page seeding itself from the stored status mid-load sees it too
	assert_eq!(status.lock().unwrap().progress, Some(0.5));

	// once the status has moved on, late progress neither edits nor emits
	*status.lock().unwrap() = EngineStatus::ready(Some("gemma-4-E4B"));
	assert!(on_progress(0.9));
	assert_eq!(emitted.lock().unwrap().len(), 2);
	assert_eq!(status.lock().unwrap().progress, None);

	// a cancel aborts the load
	cancel.store(true, Ordering::SeqCst);
	assert!(!on_progress(0.95));
}

fn describe_idle(engine: &FakeEngine) -> super::idle::IdleLlm {
	super::idle::IdleLlm {
		model_id: engine.id.clone(),
		built_ctx: engine.built_ctx,
		trained_ctx: Some(FAKE_TRAINED_CTX),
	}
}

#[test]
fn an_engine_kept_by_a_rollback_is_woken_as_it_was_not_as_the_settings_ask() {
	let (state, _dir) = temp_state("idle-wake-rollback");
	let spec = llm_spec("gemma-4-E4B");
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	// 131072 was saved, did not fit, and the engine at 8192 stayed
	state
		.mutate_ai_settings(|s| s.apply_updates(&serde_json::json!({ "llmCtxTokens": 131072 })))
		.expect("ctx-only save commits");
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: 8192,
	});
	let kept = EngineStatus::new(
		EngineState::Ready,
		Some(spec.id),
		Some("could not reload gemma-4-E4B with the new settings"),
	);
	*state.llm_status.lock().unwrap() = kept.clone();
	assert!(state.vacate_when_idle(&slot, &state.llm_status, Duration::ZERO, describe_idle));

	let loads = Mutex::new(Vec::new());
	state.wake_idle_llm_with(&RecordingEvents::new(), &|spec, window| {
		loads.lock().unwrap().push((spec.id.to_string(), window));
		*state.llm_status.lock().unwrap() = EngineStatus::ready(Some(spec.id));
		true
	});
	assert_eq!(*loads.lock().unwrap(), vec![(spec.id.to_string(), 8192)]);
	// the change is still not applied, and still says so
	assert_eq!(*state.llm_status.lock().unwrap(), kept);
}

#[test]
fn a_failed_context_change_of_an_idle_model_keeps_it_answering() {
	let (state, _dir) = temp_state("idle-ctx-fail");
	let spec = llm_spec("gemma-4-E4B");
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: 8192,
	});
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	assert!(state.vacate_when_idle(&slot, &status, Duration::ZERO, describe_idle));

	// a load at another window is not the unloaded engine
	assert_eq!(state.take_idle_llm(spec.id, 131072), None);
	let restored = Mutex::new(Vec::new());
	let err = failing_llm_swap(&state, &spec, &slot, &status, "out of memory", &restored)
		.expect_err("the bigger window did not load");
	assert!(err.contains("keeps running as before"), "{err}");
	{
		let status = status.lock().unwrap();
		assert_eq!(status.state, EngineState::Ready);
		assert_eq!(status.error.as_deref(), Some(err.as_str()));
	}

	// a load at its own window is, and failing that leaves nothing
	assert!(state.take_idle_llm(spec.id, 8192).is_some());
	failing_llm_swap(&state, &spec, &slot, &status, "out of memory", &restored)
		.expect_err("the engine itself did not load");
	assert_eq!(status.lock().unwrap().state, EngineState::Error);
}

#[test]
fn an_unused_llm_is_unloaded_but_stays_ready() {
	let (state, _dir) = temp_state("idle-unload");
	let spec = llm_spec("gemma-4-E4B");
	let slot = FakeSlot::with(FakeEngine {
		id: spec.id.to_string(),
		built_ctx: 0,
	});
	let status = Mutex::new(EngineStatus::ready(Some(spec.id)));
	let idle = |after: Duration| state.vacate_when_idle(&slot, &status, after, describe_idle);

	// used a moment ago
	assert!(!idle(Duration::from_secs(3600)));
	// a generation is running, however long ago it started
	state.active_generations.store(1, Ordering::SeqCst);
	assert!(!idle(Duration::ZERO));
	state.active_generations.store(0, Ordering::SeqCst);
	// a load or delete owns the slot
	state.llm_loading.store(true, Ordering::SeqCst);
	assert!(!idle(Duration::ZERO));
	state.llm_loading.store(false, Ordering::SeqCst);
	assert!(slot.installed().is_some(), "nothing touched it so far");

	assert!(idle(Duration::ZERO));
	assert!(slot.installed().is_none(), "the memory is free");
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(spec.id)));
	assert!(!state.llm_loading.load(Ordering::SeqCst), "claim released");
	assert!(!idle(Duration::ZERO), "nothing left to unload");
}

#[test]
fn cancelling_or_failing_a_load_keeps_the_idle_model_available() {
	let (state, _dir) = temp_state("idle-rollback");
	let idle = llm_spec("gemma-4-E2B-qat");
	let other = llm_spec("gemma-4-E4B");
	let slot = FakeSlot::empty();
	let status = Mutex::new(EngineStatus::ready(Some(idle.id)));
	let restored = Mutex::new(Vec::new());

	// the wake itself is cancelled: idle again, loadable again
	let err = failing_llm_swap(
		&state,
		&idle,
		&slot,
		&status,
		super::loading::LOAD_CANCELLED,
		&restored,
	)
	.expect_err("cancelled");
	assert_eq!(err, "model load cancelled");
	assert_eq!(*status.lock().unwrap(), EngineStatus::ready(Some(idle.id)));

	// a failed switch names the model that still answers
	let err = failing_llm_swap(&state, &other, &slot, &status, "bad header", &restored)
		.expect_err("failed");
	assert!(err.contains("gemma-4-E2B-qat is still active"), "{err}");
	assert!(err.contains("bad header"), "{err}");
	{
		let status = status.lock().unwrap();
		assert_eq!(status.state, EngineState::Ready);
		assert_eq!(status.model_id.as_deref(), Some(idle.id));
	}

	// but a model that does not load again is not ready
	failing_llm_swap(&state, &idle, &slot, &status, "bad header", &restored).expect_err("failed");
	assert_eq!(status.lock().unwrap().state, EngineState::Error);
	assert!(restored.lock().unwrap().is_empty(), "nothing was reloaded");
}

/// The startup sequence up to a crash: both slots are announced as
/// loading first (the migration can run for minutes after that), and
/// then the speech model's native load takes the process down.
#[test]
fn a_crash_in_one_startup_load_is_blamed_on_that_model_only() {
	use crate::models::load_guard::Marker;
	let (state, dir) = temp_state("swap-crash-record");
	let stt = stt_spec("whisper-small-en");
	let llm = llm_spec("gemma-4-E4B");
	for spec in [&stt, &llm] {
		std::fs::write(state.model_path(spec), b"stub").expect("model file");
	}
	let mut settings = state.ai_settings();
	settings.stt_engine = crate::models::SpeechEngine::Whisper;
	settings.stt_model = stt.id.into();
	settings.llm_model = llm.id.into();
	let events = RecordingEvents::new();

	crate::models::loader::publish_startup_plan(
		&state,
		&events,
		&settings,
		0,
		false,
		&Marker::default(),
	);
	assert_eq!(events.snapshot().len(), 2, "both slots are announced");
	assert!(
		Marker::read(dir.path()).is_empty(),
		"no engine is being created yet"
	);

	// what the next launch would find if the native code ended the process
	let during_load = Mutex::new(Marker::default());
	let during_rollback = Mutex::new(Marker::default());
	let previous = stt_spec("whisper-tiny-en");
	let slot = FakeSlot::with(FakeEngine {
		id: previous.id.to_string(),
		built_ctx: 0,
	});
	state
		.swap_engine(
			&events,
			&stt,
			&state.stt_status,
			crate::notify_stt,
			&slot,
			model_id_of,
			|engine| model_id_of(engine) == stt.id,
			|| Ok(()),
			|_path| {
				*during_load.lock().unwrap() = Marker::read(dir.path());
				Err("corrupt file".into())
			},
			|_prev| {
				*during_rollback.lock().unwrap() = Marker::read(dir.path());
				Ok(())
			},
			true,
			false,
			|| true,
			Duration::ZERO,
		)
		.expect_err("the load failed");
	let only_stt = |id: &str| Marker {
		llm: None,
		stt: Some(id.to_string()),
	};
	assert_eq!(*during_load.lock().unwrap(), only_stt(stt.id));
	// restoring the previous engine is a native load of that engine
	assert_eq!(*during_rollback.lock().unwrap(), only_stt(previous.id));
	assert!(
		Marker::read(dir.path()).is_empty(),
		"a load the app survived leaves no record"
	);
}
