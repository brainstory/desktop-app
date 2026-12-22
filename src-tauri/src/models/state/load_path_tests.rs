use super::{AppState, EngineStatus};
use crate::StatusEvents;
use std::sync::Mutex;

struct RecordingEvents(Mutex<Vec<String>>);

impl RecordingEvents {
	fn new() -> Self {
		Self(Mutex::new(Vec::new()))
	}
}

impl StatusEvents for RecordingEvents {
	fn llm_status(&self, status: &super::EngineStatus) {
		self.0
			.lock()
			.unwrap()
			.push(format!("llm:{:?}:{:?}", status.state, status.model_id));
	}
	fn stt_status(&self, status: &super::EngineStatus) {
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

fn stt_spec() -> super::super::catalog::ModelSpec {
	super::super::catalog::find_model("whisper-small-en", super::super::catalog::ModelKind::Stt)
		.expect("catalog model")
		.clone()
}

#[test]
fn a_stale_load_request_is_refused_before_any_status_change() {
	let (state, _dir) = temp_state("load-stale");
	let spec = stt_spec();
	// the load was decided at generation 0; a save has since changed
	// which speech model is wanted (generation 1)
	state
		.mutate_ai_settings(|s| {
			s.stt_model = "whisper-base-en".into();
			Ok(())
		})
		.expect("newer save commits");
	let events = RecordingEvents::new();

	let result = state.load_stt_events(&events, &spec, 0);

	let err = result.expect_err("a stale load request must be refused");
	assert!(err.contains("settings changed"), "{err}");
	// refused before any status change: the status mutex still says
	// missing, and the only event (the wrapper's unconditional
	// final emit, unchanged from before) re-states that same
	// missing status - no loading blip ever published
	assert_eq!(*state.stt_status.lock().unwrap(), EngineStatus::missing());
	assert_eq!(
		events.0.lock().unwrap().as_slice(),
		["stt:Missing:None".to_string()].as_slice(),
		"no loading/ready/error may be published for a stale load"
	);
	// ...and the slot claim was released on the way out
	assert!(!state.stt_loading.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_busy_slot_refuses_a_load_without_touching_status() {
	let (state, _dir) = temp_state("load-busy");
	let spec = stt_spec();
	state
		.stt_loading
		.store(true, std::sync::atomic::Ordering::SeqCst);
	let events = RecordingEvents::new();

	let result = state.load_stt_events(&events, &spec, 0);

	let err = result.expect_err("a busy slot must refuse the load");
	assert!(err.contains("already loading"), "{err}");
	assert_eq!(*state.stt_status.lock().unwrap(), EngineStatus::missing());
	assert!(events.0.lock().unwrap().is_empty());
	// the running load keeps its slot
	assert!(state.stt_loading.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_commit_that_leaves_speech_routing_alone_does_not_refuse_a_speech_load() {
	let (state, _dir) = temp_state("load-unrelated-commit");
	let spec = stt_spec();
	// commits since generation 0 that change nothing the speech slot
	// loads from: an LLM activation, a language, a secret
	state
		.mutate_ai_settings(|s| {
			s.llm_model = "gemma-4-E4B".into();
			s.stt_language = "fr-FR".into();
			s.hf_token = "fake-test-token".into();
			Ok(())
		})
		.expect("unrelated save commits");
	let events = RecordingEvents::new();

	// no model file exists, so the load itself fails - but as a load
	// that ran, not as one refused for being stale
	let err = state
		.load_stt_events(&events, &spec, 0)
		.expect_err("there is no model file to load");
	assert!(!err.contains("settings changed"), "{err}");
	assert_eq!(
		events.0.lock().unwrap().first().map(String::as_str),
		Some("stt:Loading:Some(\"whisper-small-en\")"),
		"the load started"
	);
}

#[test]
fn a_panicking_load_releases_its_slot() {
	// the claim is a drop guard: unwinding out of a load must not leave
	// the slot busy for the rest of the session
	let flag = std::sync::atomic::AtomicBool::new(false);
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _claim = super::EngineSlotClaim::try_acquire(&flag).expect("free slot");
		assert!(super::EngineSlotClaim::try_acquire(&flag).is_none(), "held");
		panic!("the load panicked");
	}));
	assert!(result.is_err());
	assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_retired_load_that_emptied_its_slot_reconciles_to_the_current_settings() {
	// The state a load leaves behind when newer settings retire it after
	// it vacated the slot: "loading" published, nothing resident. Its
	// wrapper must not hand that back - here the current settings name a
	// model that is not downloaded, so the truthful status is "missing".
	let (state, _dir) = temp_state("load-abandoned");
	let spec = stt_spec();
	std::fs::write(state.model_path(&spec), b"stub").expect("model file");
	state
		.mutate_ai_settings(|s| {
			s.stt_engine = crate::models::SpeechEngine::Whisper;
			s.stt_mode = crate::models::SttMode::Local;
			s.stt_model = "whisper-base-en".into(); // not downloaded
			Ok(())
		})
		.expect("newer save commits");
	*state.stt_status.lock().unwrap() = EngineStatus::loading(spec.id);
	let events = RecordingEvents::new();

	// decided at generation 0: refused as stale
	let err = state.load_stt_events(&events, &spec, 0).expect_err("stale");
	assert!(err.contains("settings changed"), "{err}");
	assert_eq!(
		*state.stt_status.lock().unwrap(),
		EngineStatus::missing(),
		"the slot was reconciled instead of staying on loading"
	);
	assert!(!state.stt_loading.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn a_cancel_left_over_from_before_does_not_abort_the_next_llm_load() {
	let (state, _dir) = temp_state("load-stale-cancel");
	let spec =
		super::super::catalog::find_model("gemma-4-E4B", super::super::catalog::ModelKind::Llm)
			.expect("catalog model")
			.clone();
	// Cancel was pressed when nothing was loading (or during a rollback)
	state
		.llm_load_cancel
		.store(true, std::sync::atomic::Ordering::SeqCst);
	// make this request a refused one, so no native load runs in a unit
	// test: the flag must be gone once a load has claimed the slot
	state
		.mutate_ai_settings(|s| {
			s.llm_model = "gemma-4-E2B-qat".into();
			s.llm_ctx_tokens = 32768;
			Ok(())
		})
		.expect("newer save commits");
	let events = RecordingEvents::new();
	let err = state.load_llm_events(&events, &spec, 0).expect_err("stale");
	assert!(err.contains("settings changed"), "{err}");
	assert!(
		!state
			.llm_load_cancel
			.load(std::sync::atomic::Ordering::SeqCst),
		"a load start clears a cancel that was not meant for it"
	);
}
