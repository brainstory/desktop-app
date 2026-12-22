pub mod app;
pub mod apple;
mod commands;
pub mod cpu;
pub mod db;
pub mod denoise;
pub mod keys;
pub mod llm;
pub mod models;
mod notify;
pub mod prompts;
pub mod reactions;
mod reminders;
pub mod secrets;
pub mod stt;
pub mod stt_apple;
pub mod types;
pub mod vad;
pub mod voice;

use jiff::Timestamp;
use tauri::{Emitter, Listener, Manager, WindowEvent, Wry};

use models::loader::{
	notify_llm, notify_stt, plan_model_load, spawn_idle_unloader, spawn_migration_and_model_loader,
	spawn_model_loader, AppStatusEvents, LlmPlan, StatusEvents, WhisperPlan,
};
use models::{AiSettings, AppState};

// re-imported at the root so sibling modules keep their crate::-paths
// after the app-shell and loader code moved out of this file
use app::{
	apply_presence, open_new_idea, quick_capture_enabled, register_quick_capture_shortcut,
	setup_tray, shutdown_and_exit, sync_tray_reminder_check, QUICK_CAPTURE_SHORTCUT,
};

/// Tell the user why the app cannot start, then end the process.
///
/// Not `blocking_show()`: setup runs on the main thread, and on Linux
/// the dialog is drawn by the very event loop a blocking call would
/// stall - the app hung on a blank window instead of explaining itself.
/// The dialog is shown asynchronously and the process exits from its
/// callback; setup returns Ok so the event loop keeps running for it.
/// Nothing else has started at that point (no managed state, no tray),
/// which is why the window and exit handlers tolerate a missing
/// AppState.
fn fail_startup(app: &tauri::App, message: String) {
	use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
	// the page behind the dialog has no backend to talk to
	for window in app.webview_windows().values() {
		window.hide().ok();
	}
	app.dialog()
		.message(message)
		.title("Brainstory")
		.kind(MessageDialogKind::Error)
		.show(|_| {
			log::logger().flush();
			// _exit, like every other way out (see shutdown_and_exit)
			unsafe { libc::_exit(1) }
		});
}

/// Tell the user that the library they are looking at is new because
/// the old file was damaged, and where the old file went. Without this
/// the recovery looked exactly like data loss.
fn announce_quarantine(app: &tauri::App, quarantined: std::path::PathBuf) {
	use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
	let handle = app.handle().clone();
	app.dialog()
		.message(format!(
			"Brainstory's library file was damaged and could not be opened, so a new, empty library was started.\n\nYour previous data was not deleted. It was set aside as:\n{}",
			quarantined.display()
		))
		.title("Brainstory")
		.kind(MessageDialogKind::Warning)
		.buttons(MessageDialogButtons::OkCancelCustom(
			"Show file".into(),
			"OK".into(),
		))
		.show(move |show_file| {
			if show_file {
				use tauri_plugin_opener::OpenerExt;
				if let Err(e) = handle.opener().reveal_item_in_dir(&quarantined) {
					log::warn!("failed to reveal the quarantined database: {e}");
				}
			}
		});
}

/// One-time app setup: data dir, database, managed state, tray,
/// reminders and the startup model load. Split out of [`run`] so
/// rustfmt covers the body (it silently skips oversized closures).
fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
	secrets::init_service(&app.config().identifier);
	let data_dir = match app.path().app_data_dir() {
		Ok(dir) => dir,
		Err(e) => {
			// Without the data dir there is nowhere to open (or
			// quarantine) the database; tell the user instead of
			// panicking invisibly behind a GUI launch.
			log::error!("failed to resolve app data dir: {e}");
			fail_startup(
				app,
				format!("Brainstory could not locate its data directory and cannot start.\n\n{e}"),
			);
			return Ok(());
		}
	};
	std::fs::create_dir_all(data_dir.join("models")).ok();
	// Secrets can fall back to plaintext rows in this folder when
	// no keychain is available: keep it owner-only (best effort).
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700));
	}
	// Drop only .part files that can never be resumed; a download
	// interrupted by a quit continues from its .part next time.
	models::sweep_stale_part_files(&data_dir.join("models"), &models::primary_hub_cache());
	prompts::init_overrides(&data_dir);
	llm::sampling::init_overrides(&data_dir);

	// before the first engine load, so its diagnostics reach the log
	native_log::install();

	let (db, quarantined) = match open_database(&data_dir) {
		Ok(opened) => opened,
		Err(message) => {
			// The app cannot start without its data store; a native
			// dialog is the only way to tell the user why nothing
			// launched.
			log::error!("{message}");
			fail_startup(
				app,
				format!(
					"Brainstory could not open its data store and cannot start.\n\n{message}\n\nYour data directory:\n{}",
					data_dir.display()
				),
			);
			return Ok(());
		}
	};
	// Persist the speech-engine default for fresh installs once,
	// here: resolving a settings *read* must never write.
	if db.get_setting(keys::setting::AI_STT_ENGINE).is_none() {
		let default = models::default_stt_engine(&db);
		if let Err(e) = db.set_setting(keys::setting::AI_STT_ENGINE, default.as_str()) {
			log::warn!("failed to persist default speech engine: {e}");
		}
	}
	if db.get_setting(keys::setting::CREATED_AT).is_none() {
		// naive UTC, no trailing Z (the frontend appends it itself)
		let now = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S").to_string();
		if let Err(e) = db.set_setting(keys::setting::CREATED_AT, &now) {
			log::error!("failed to record account creation date: {e}");
		}
	}

	app.manage(AppState::new(db, data_dir));
	if let Some(quarantined) = quarantined {
		announce_quarantine(app, quarantined);
	}

	// the preferred microphone, read once (an unplugged device
	// falls back to the default inside voice.rs)
	if let Some(preferred) = app
		.state::<AppState>()
		.db
		.get_setting(keys::setting::INPUT_DEVICE)
	{
		voice::set_preferred_device(&preferred);
	}

	// The microphone can vanish mid-recording (headset unplugged): tell
	// the page, which ends the recording and transcribes what it has,
	// instead of letting the user talk into a dead device.
	{
		let app = app.handle().clone();
		voice::set_capture_failure_listener(move |reason| {
			if let Err(e) = app.emit("voice-capture-failed", reason) {
				log::warn!("failed to report the lost microphone: {e}");
			}
		});
	}

	setup_tray(app)?;
	// Quick capture is on by default; a stored "false" releases
	// the global shortcut for another app (settings can re-enable).
	if quick_capture_enabled(&app.state::<AppState>().db) {
		register_quick_capture_shortcut(app.handle());
	}

	// Apply the dock/tray visibility preferences from settings.
	{
		let state = app.state::<AppState>();
		let dock = state
			.db
			.get_setting(keys::setting::SHOW_IN_DOCK)
			.map(|v| v == "true")
			.unwrap_or(true);
		let tray = state
			.db
			.get_setting(keys::setting::SHOW_IN_TRAY)
			.map(|v| v == "true")
			.unwrap_or(true);
		apply_presence(app.handle(), dock, tray);
	}

	reminders::spawn(app.handle().clone());
	spawn_idle_unloader(app.handle().clone());

	// Dev-only startup diagnostic: after the onboarding redirect
	// settles, a JS error would have renamed the window title (see
	// the on_page_load error hook). Never ships in release builds.
	if cfg!(debug_assertions) {
		if let Some(window) = app.get_webview_window("main") {
			std::thread::spawn(move || {
				std::thread::sleep(std::time::Duration::from_secs(6));
				let url = window
					.url()
					.map(|u| u.to_string())
					.unwrap_or_else(|e| format!("<url err: {e}>"));
				let title = window
					.title()
					.unwrap_or_else(|e| format!("<title err: {e}>"));
				log::info!("[startup check] url={url} title={title}");
			});
		}
	}
	// Read the generation BEFORE the settings: a save committing
	// between the two reads must leave this run stale (it defers to
	// the save's own loader) rather than plan from a superseded
	// snapshot it mistakes for current.
	let startup_generation = app
		.state::<AppState>()
		.ai_settings_generation
		.load(std::sync::atomic::Ordering::SeqCst);
	let startup_app = app.handle().clone();
	// Off the main thread: the secret migration and the settings load
	// read the keychain, which can block on a locked keyring or an
	// access prompt - and the window already exists, so on this thread
	// that was a frozen blank window.
	std::thread::spawn(move || start_models(startup_app, startup_generation));

	// Recordings a previous run was quit or crashed out of analysing. Only
	// the macOS speech engine parks any on disk; whichever engine is
	// chosen now, they must not outlive that run.
	if cfg!(target_os = "macos") {
		std::thread::spawn(stt_apple::remove_stale_temp_audio);
	}

	Ok(())
}

/// Shown on a model that was loading when the previous run died.
const INTERRUPTED_LOAD: &str = "Brainstory closed unexpectedly while loading this model last time, so it was not loaded automatically. Activate it again to retry, or choose another model.";

/// The background half of startup: move legacy secrets into the
/// keychain, read the settings and load the active models - except a
/// model whose load the previous run did not survive (see
/// [`load_guard`]).
fn start_models(app: tauri::AppHandle, generation: u64) {
	// is there anywhere to show the tray icon? (asks the session bus
	// through a helper process, hence not on the main thread)
	app::refresh_tray_host();
	let state = app.state::<AppState>();
	// Move any plaintext secrets from early builds into the keychain.
	secrets::migrate_from_db(&state.db);
	let settings = AiSettings::load(&state.db);
	let plan = plan_model_load(&settings, apple::speech_available(), |spec| {
		state.is_model_downloaded(spec)
	});
	let suspects = suspect_loads(&load_guard::Marker::read(&state.data_dir), &plan);
	// from here on every load is recorded while it runs
	let guard = std::sync::Arc::new(load_guard::Guard::new(&state.data_dir, suspects.clone()));
	for (event, slot) in [
		("llm-status", load_guard::Slot::Llm),
		("stt-status", load_guard::Slot::Stt),
	] {
		let guard = guard.clone();
		// listeners run inside emit(), on the loader's thread: the
		// marker is on disk before the native load begins
		app.listen_any(event, move |event| {
			guard.observe(slot, load_guard::loading_model(event.payload()).as_deref());
		});
	}
	if suspects.is_empty() {
		spawn_migration_and_model_loader(app.clone(), settings, generation);
		return;
	}

	// A native load that ends the process (an illegal instruction, a
	// ggml abort, the OOM killer) would otherwise repeat on every
	// launch, before the user can reach the settings that pick another
	// model. Leave that model unloaded and say why.
	let events = AppStatusEvents(&app);
	if let Some(id) = &suspects.llm {
		log::error!("not loading {id}: the previous run ended while it was loading");
		if !state.llm_settings_stale(generation) {
			*state.llm_status.lock().unwrap_or_else(|e| e.into_inner()) =
				models::EngineStatus::error(Some(id), INTERRUPTED_LOAD);
			state.emit_llm_status_events(&events);
		}
	}
	if let Some(id) = &suspects.stt {
		log::error!("not loading {id}: the previous run ended while it was loading");
		if !state.stt_settings_stale(generation) {
			// with Apple Speech transcribing, the skipped model was only
			// the fallback behind it: speech-to-text still works (the
			// status the loader itself reports for that plan)
			let status = if plan.stt_status == Some(models::loader::SttStatusPlan::AppleReady) {
				models::EngineStatus::ready(Some("apple-speech"))
			} else {
				models::EngineStatus::error(Some(id), INTERRUPTED_LOAD)
			};
			*state.stt_status.lock().unwrap_or_else(|e| e.into_inner()) = status;
			state.emit_stt_status_events(&events);
		}
	}
	// the rest of the normal startup path, for the slot that is fine
	models::migrate_legacy_models(&state.models_dir(), &models::primary_hub_cache());
	if suspects.llm.is_none() {
		models::loader::reconcile_slot_to_current(&state, &events, models::ModelKind::Llm);
	}
	if suspects.stt.is_none() {
		models::loader::reconcile_slot_to_current(&state, &events, models::ModelKind::Stt);
	}
}

/// Which of the loads planned for this launch were still running when
/// the previous run ended: the entries of its leftover marker that name
/// the very model this launch would load again. A marker for a model
/// that is no longer selected (or no longer loaded locally) is moot.
fn suspect_loads(
	interrupted: &load_guard::Marker,
	plan: &models::loader::LoadPlan,
) -> load_guard::Marker {
	let llm = match plan.llm {
		LlmPlan::Load(id) => interrupted.llm.as_deref().filter(|left| *left == id),
		_ => None,
	};
	let stt = match plan.whisper {
		WhisperPlan::Load(id) => interrupted.stt.as_deref().filter(|left| *left == id),
		_ => None,
	};
	load_guard::Marker {
		llm: llm.map(str::to_owned),
		stt: stt.map(str::to_owned),
	}
}

/// A record on disk of the native model loads in progress, so a load
/// that takes the whole process down is known to the next launch.
mod load_guard {
	use std::path::{Path, PathBuf};
	use std::sync::Mutex;

	const FILE_NAME: &str = "model-load.marker";

	#[derive(Debug, Clone, Copy, PartialEq, Eq)]
	pub(crate) enum Slot {
		Llm,
		Stt,
	}

	/// The model each engine slot is loading (None = not loading).
	#[derive(Debug, Default, Clone, PartialEq, Eq)]
	pub(crate) struct Marker {
		pub(crate) llm: Option<String>,
		pub(crate) stt: Option<String>,
	}

	impl Marker {
		pub(crate) fn is_empty(&self) -> bool {
			self.llm.is_none() && self.stt.is_none()
		}

		/// What the previous run left behind (empty when it finished or
		/// failed its loads normally).
		pub(crate) fn read(data_dir: &Path) -> Self {
			std::fs::read_to_string(data_dir.join(FILE_NAME))
				.map(|text| Self::parse(&text))
				.unwrap_or_default()
		}

		fn parse(text: &str) -> Self {
			let mut marker = Self::default();
			for line in text.lines() {
				match line.split_once('=') {
					Some(("llm", id)) if !id.trim().is_empty() => {
						marker.llm = Some(id.trim().into())
					}
					Some(("stt", id)) if !id.trim().is_empty() => {
						marker.stt = Some(id.trim().into())
					}
					_ => {}
				}
			}
			marker
		}

		fn render(&self) -> String {
			let mut text = String::new();
			for (slot, id) in [("llm", &self.llm), ("stt", &self.stt)] {
				if let Some(id) = id {
					text.push_str(&format!("{slot}={id}\n"));
				}
			}
			text
		}
	}

	/// The model id of a `loading` engine-status event payload, None for
	/// any settled status.
	pub(crate) fn loading_model(payload: &str) -> Option<String> {
		let status: serde_json::Value = serde_json::from_str(payload).ok()?;
		(status.get("state")?.as_str()? == "loading")
			.then(|| status.get("model_id")?.as_str().map(str::to_owned))
			.flatten()
	}

	struct Inner {
		marker: Marker,
		/// slots whose entry is a load the previous run died in: it stays
		/// on disk until that slot starts a load again (a retry, another
		/// model), so the model is skipped on every launch, not on every
		/// other one
		held_llm: bool,
		held_stt: bool,
	}

	pub(crate) struct Guard {
		path: PathBuf,
		inner: Mutex<Inner>,
	}

	impl Guard {
		/// Start recording, carrying over `suspects` (the previous run's
		/// interrupted loads that are still selected).
		pub(crate) fn new(data_dir: &Path, suspects: Marker) -> Self {
			let guard = Self {
				path: data_dir.join(FILE_NAME),
				inner: Mutex::new(Inner {
					held_llm: suspects.llm.is_some(),
					held_stt: suspects.stt.is_some(),
					marker: suspects,
				}),
			};
			guard.persist(&guard.inner.lock().unwrap_or_else(|e| e.into_inner()).marker);
			guard
		}

		/// One status change of `slot`: `loading` is the model it started
		/// loading, None when it settled (ready, failed, unloaded).
		pub(crate) fn observe(&self, slot: Slot, loading: Option<&str>) {
			let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
			let inner = &mut *inner;
			let (entry, held) = match slot {
				Slot::Llm => (&mut inner.marker.llm, &mut inner.held_llm),
				Slot::Stt => (&mut inner.marker.stt, &mut inner.held_stt),
			};
			let next = match loading {
				Some(id) => {
					*held = false;
					Some(id.to_owned())
				}
				None if *held => return,
				None => None,
			};
			// load progress repeats the same status many times a second
			if *entry == next {
				return;
			}
			*entry = next;
			self.persist(&inner.marker);
		}

		fn persist(&self, marker: &Marker) {
			let result = if marker.is_empty() {
				match std::fs::remove_file(&self.path) {
					Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
					_ => Ok(()),
				}
			} else {
				std::fs::write(&self.path, marker.render())
			};
			if let Err(e) = result {
				log::warn!("failed to update the model-load marker: {e}");
			}
		}
	}

	#[cfg(test)]
	mod tests {
		use super::{loading_model, Guard, Marker, Slot};

		fn marker(llm: Option<&str>, stt: Option<&str>) -> Marker {
			Marker {
				llm: llm.map(Into::into),
				stt: stt.map(Into::into),
			}
		}

		#[test]
		fn the_marker_survives_a_round_trip_and_ignores_junk() {
			for case in [
				marker(None, None),
				marker(Some("gemma-4-E4B"), None),
				marker(None, Some("whisper-small")),
				marker(Some("a"), Some("b")),
			] {
				assert_eq!(Marker::parse(&case.render()), case);
			}
			assert_eq!(
				Marker::parse("garbage\nllm=\nother=x\nstt= tiny \n"),
				marker(None, Some("tiny"))
			);
		}

		#[test]
		fn only_a_loading_status_names_a_model_in_flight() {
			use crate::models::EngineStatus;
			let payload = |status: EngineStatus| serde_json::to_string(&status).unwrap();
			// the real event payloads, so a renamed field fails here
			assert_eq!(
				loading_model(&payload(EngineStatus::loading("gemma-4-E4B"))).as_deref(),
				Some("gemma-4-E4B")
			);
			for settled in [
				EngineStatus::ready(Some("gemma-4-E4B")),
				EngineStatus::error(Some("gemma-4-E4B"), "boom"),
				EngineStatus::missing(),
				EngineStatus::external(),
			] {
				assert_eq!(loading_model(&payload(settled)), None);
			}
			assert_eq!(loading_model("not json"), None);
		}

		#[test]
		fn a_load_is_on_disk_while_it_runs_and_gone_when_it_settles() {
			let dir = tempfile::tempdir().expect("tempdir");
			let guard = Guard::new(dir.path(), Marker::default());
			assert_eq!(Marker::read(dir.path()), marker(None, None));

			guard.observe(Slot::Stt, Some("whisper-small"));
			guard.observe(Slot::Llm, Some("gemma"));
			// what the next launch finds if the process dies right here
			assert_eq!(
				Marker::read(dir.path()),
				marker(Some("gemma"), Some("whisper-small"))
			);

			guard.observe(Slot::Stt, None);
			assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
			guard.observe(Slot::Llm, None);
			assert!(!dir.path().join(super::FILE_NAME).exists());
		}

		#[test]
		fn an_interrupted_load_stays_recorded_until_that_slot_loads_again() {
			let dir = tempfile::tempdir().expect("tempdir");
			let guard = Guard::new(dir.path(), marker(Some("gemma"), None));
			// the "not loaded automatically" error status this launch
			// publishes must not clear the record...
			guard.observe(Slot::Llm, None);
			assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
			// ...nor may the other slot's ordinary load
			guard.observe(Slot::Stt, Some("whisper-small"));
			guard.observe(Slot::Stt, None);
			assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
			// a retry that succeeds clears it
			guard.observe(Slot::Llm, Some("gemma"));
			guard.observe(Slot::Llm, None);
			assert_eq!(Marker::read(dir.path()), marker(None, None));
		}

		#[test]
		fn choosing_another_model_replaces_the_interrupted_record() {
			let dir = tempfile::tempdir().expect("tempdir");
			let guard = Guard::new(dir.path(), marker(Some("gemma"), None));
			guard.observe(Slot::Llm, Some("qwen"));
			assert_eq!(Marker::read(dir.path()), marker(Some("qwen"), None));
			guard.observe(Slot::Llm, None);
			assert_eq!(Marker::read(dir.path()), marker(None, None));
		}
	}
}

/// Forwards the native engines' own diagnostics (llama.cpp, ggml,
/// whisper.cpp) to the app log. They print to stderr by default, which
/// nobody sees in a GUI launch (and which does not exist in a Windows
/// release build): a failed load then read "null result from llama cpp"
/// with the actual reason lost.
mod native_log {
	use std::cell::RefCell;
	use std::ffi::{c_char, c_void, CStr};

	use llama_cpp_sys_2::ggml_log_level;

	/// What one callback invocation is: the start of a message at a
	/// level, or more text for the message before it.
	#[derive(Debug, Clone, Copy, PartialEq, Eq)]
	enum Chunk {
		/// Some(level) is forwarded; None (info, debug) is dropped - the
		/// engines narrate every load in hundreds of info lines
		Start(Option<log::Level>),
		Continue,
	}

	fn chunk_for(level: ggml_log_level) -> Chunk {
		match level {
			llama_cpp_sys_2::GGML_LOG_LEVEL_ERROR => Chunk::Start(Some(log::Level::Error)),
			llama_cpp_sys_2::GGML_LOG_LEVEL_WARN => Chunk::Start(Some(log::Level::Warn)),
			llama_cpp_sys_2::GGML_LOG_LEVEL_CONT => Chunk::Continue,
			_ => Chunk::Start(None),
		}
	}

	/// Longest partial line kept while waiting for its newline.
	const MAX_PENDING: usize = 8 * 1024;

	/// Reassembles lines: the engines emit a message in pieces, the
	/// later ones at the `CONT` level, and end a line with a newline.
	#[derive(Default)]
	struct LineBuffer {
		level: Option<log::Level>,
		pending: String,
	}

	impl LineBuffer {
		/// Feed one piece; returns the lines it completed.
		fn push(&mut self, chunk: Chunk, text: &str) -> Vec<(log::Level, String)> {
			let mut lines = Vec::new();
			if let Chunk::Start(level) = chunk {
				// a new message ends an unterminated one
				self.flush(&mut lines);
				self.level = level;
			}
			let Some(level) = self.level else {
				return lines;
			};
			self.pending.push_str(text);
			while let Some(end) = self.pending.find('\n') {
				let line: String = self.pending.drain(..=end).collect();
				let line = line.trim();
				if !line.is_empty() {
					lines.push((level, line.to_owned()));
				}
			}
			if self.pending.len() > MAX_PENDING {
				self.flush(&mut lines);
			}
			lines
		}

		fn flush(&mut self, lines: &mut Vec<(log::Level, String)>) {
			let pending = std::mem::take(&mut self.pending);
			let line = pending.trim();
			if let (Some(level), false) = (self.level, line.is_empty()) {
				lines.push((level, line.to_owned()));
			}
		}
	}

	thread_local! {
		/// per thread: a message and its continuations come from the
		/// thread that is logging
		static LINES: RefCell<LineBuffer> = RefCell::new(LineBuffer::default());
	}

	/// `user_data` for the whisper.cpp hook; llama.cpp and ggml use null.
	const WHISPER: usize = 1;

	unsafe extern "C" fn forward(
		level: ggml_log_level,
		text: *const c_char,
		user_data: *mut c_void,
	) {
		if text.is_null() {
			return;
		}
		// SAFETY: the engines pass a NUL-terminated string that lives
		// for the duration of the call.
		let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
		let target = if user_data as usize == WHISPER {
			"whisper.cpp"
		} else {
			"llama.cpp"
		};
		// a panic must not unwind into C
		let _ = std::panic::catch_unwind(|| {
			let lines = LINES
				.try_with(|buffer| buffer.borrow_mut().push(chunk_for(level), &text))
				.unwrap_or_default();
			for (level, line) in lines {
				log::log!(target: target, level, "{line}");
			}
		});
	}

	/// Route the engines' warnings and errors into the app log. Call
	/// once, before the first model load.
	pub(crate) fn install() {
		// SAFETY: both setters only store the callback and the opaque
		// tag; `forward` is a plain function that stays valid for the
		// life of the process.
		unsafe {
			llama_cpp_sys_2::llama_log_set(Some(forward), std::ptr::null_mut());
			whisper_rs_sys::whisper_log_set(Some(forward), WHISPER as *mut c_void);
		}
	}

	#[cfg(test)]
	mod tests {
		use super::{chunk_for, Chunk, LineBuffer};
		use log::Level::{Error, Warn};

		#[test]
		fn warnings_and_errors_are_forwarded_and_chatter_is_not() {
			assert_eq!(
				chunk_for(llama_cpp_sys_2::GGML_LOG_LEVEL_ERROR),
				Chunk::Start(Some(Error))
			);
			assert_eq!(
				chunk_for(llama_cpp_sys_2::GGML_LOG_LEVEL_WARN),
				Chunk::Start(Some(Warn))
			);
			assert_eq!(
				chunk_for(llama_cpp_sys_2::GGML_LOG_LEVEL_INFO),
				Chunk::Start(None)
			);
			assert_eq!(
				chunk_for(llama_cpp_sys_2::GGML_LOG_LEVEL_DEBUG),
				Chunk::Start(None)
			);
			assert_eq!(
				chunk_for(llama_cpp_sys_2::GGML_LOG_LEVEL_CONT),
				Chunk::Continue
			);
		}

		#[test]
		fn a_message_split_over_continuations_becomes_one_line() {
			let mut buffer = LineBuffer::default();
			assert!(buffer
				.push(
					Chunk::Start(Some(Error)),
					"llama_model_load: error loading model: "
				)
				.is_empty());
			assert_eq!(
				buffer.push(Chunk::Continue, "unknown architecture 'foo'\n"),
				vec![(
					Error,
					"llama_model_load: error loading model: unknown architecture 'foo'".to_owned()
				)]
			);
			// several lines in one piece
			assert_eq!(
				buffer.push(Chunk::Start(Some(Warn)), "one\ntwo\n"),
				vec![(Warn, "one".to_owned()), (Warn, "two".to_owned())]
			);
		}

		#[test]
		fn dropped_levels_take_their_continuations_with_them() {
			let mut buffer = LineBuffer::default();
			assert!(buffer
				.push(Chunk::Start(None), "loading tensors")
				.is_empty());
			assert!(buffer.push(Chunk::Continue, "...\n").is_empty());
			// and an unterminated message is ended by the next one
			assert!(buffer
				.push(Chunk::Start(Some(Error)), "no newline")
				.is_empty());
			assert_eq!(
				buffer.push(Chunk::Start(None), "chatter\n"),
				vec![(Error, "no newline".to_owned())]
			);
		}
	}
}

/// The plugin stack, split out of [`run`] so the builder chain stays
/// short enough for rustfmt to format (it silently gives up past a
/// nesting/size budget, which let mis-indentation hide in the old
/// monolithic chain).
fn install_plugins(builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
	builder
		.plugin(
			// Must be the first plugin: without a registered logger every
			// log::error!/warn! in the app is silently discarded, and
			// model-load/DB diagnostics are the difference between a
			// debuggable report and a mystery.
			tauri_plugin_log::Builder::new()
				.targets([
					tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
					tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
						file_name: Some("brainstory".into()),
					}),
				])
				.level(log::LevelFilter::Info)
				// generous retention: diagnosing a model-load failure a
				// day later needs more than one 512 KB file
				.max_file_size(2_000_000)
				.rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
				.build(),
		)
		.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
			// A second launch just focuses the existing window instead of
			// running two processes against the same database.
			if let Some(window) = app.get_webview_window("main") {
				let _ = window.show();
				let _ = window.unminimize();
				let _ = window.set_focus();
			}
		}))
		.plugin(tauri_plugin_notification::init())
		.plugin(tauri_plugin_dialog::init())
		.plugin(tauri_plugin_updater::Builder::new().build())
		.plugin(tauri_plugin_process::init())
		// remember the window's size and position across launches
		.plugin(tauri_plugin_window_state::Builder::default().build())
		// opening folders/files in the system file manager (Rust-side
		// only; the capability file stays narrow)
		.plugin(tauri_plugin_opener::init())
		// the webview only ever shows the app: external links (rendered
		// Markdown has them) open in the system browser instead
		.plugin(app::navigation_guard())
		.plugin(
			// Quick capture: the shortcut handler fires even while the
			// window is hidden in the tray, so an idea can be started
			// without hunting for the app first.
			tauri_plugin_global_shortcut::Builder::new()
				.with_handler(|app, _shortcut, event| {
					if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
						open_new_idea(app);
					}
				})
				.build(),
		)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
	let builder = install_plugins(tauri::Builder::default());
	// macOS: Cmd+Q waits for the page's last autosave like the tray's
	// Quit does (see app::app_menu)
	#[cfg(target_os = "macos")]
	let builder = builder.menu(app::app_menu).on_menu_event(|app, event| {
		if event.id().as_ref() == app::APP_MENU_QUIT_ID {
			app::quit_after_page_flush(app);
		}
	});
	builder
		.invoke_handler(tauri::generate_handler![
			commands::data::get_user,
			commands::data::get_daily_status,
			commands::data::link_idea_log,
			commands::data::open_data_folder,
			commands::data::set_idea_result,
			commands::data::get_input_device,
			commands::data::list_input_devices,
			commands::data::set_input_device,
			commands::data::test_input_device,
			commands::data::open_log_folder,
			commands::data::copy_diagnostics,
			commands::data::get_all_ideas,
			commands::data::get_idea,
			commands::data::get_idea_children,
			commands::data::create_idea,
			commands::data::update_idea,
			commands::data::mark_idea_read,
			commands::data::delete_idea,
			commands::data::add_idea_note,
			commands::data::update_idea_note,
			commands::data::delete_idea_note,
			commands::data::get_log_questions,
			commands::data::submit_log,
			commands::data::get_survey_fields,
			commands::data::submit_survey,
			commands::data::get_notifications,
			commands::ai::transcribe,
			commands::ai::generate_streaming_response,
			commands::ai::regenerate_result,
			commands::ai::cancel_generation,
			commands::ai::cancel_transcription,
			commands::ai::stop_and_transcribe,
			commands::ai::retry_last_transcription,
			commands::ai::discard_last_transcription,
			commands::ai::send_test_notification,
			commands::ai::start_voice_capture,
			commands::ai::stop_voice_capture,
			commands::settings::get_user_settings,
			commands::settings::save_user_settings,
			commands::settings::set_app_presence,
			commands::settings::set_quick_capture_enabled,
			commands::settings::get_updates_enabled,
			commands::settings::set_updates_enabled,
			commands::settings::get_ai_settings,
			commands::settings::save_ai_settings,
			commands::settings::test_llm_endpoint,
			commands::settings::test_stt_endpoint,
			commands::models_cmd::list_models,
			commands::models_cmd::get_runtime_status,
			commands::models_cmd::get_apple_stt_status,
			commands::models_cmd::cancel_model_load,
			commands::models_cmd::download_model,
			commands::models_cmd::cancel_download,
			commands::models_cmd::pause_download,
			commands::models_cmd::delete_model,
			commands::models_cmd::activate_model,
			commands::share::export_idea,
			commands::share::export_markdown,
			commands::share::import_share,
			commands::reactions::get_reactions,
			commands::reactions::toggle_section_reaction,
			commands::reactions::toggle_comment_reaction,
			app::prepare_for_update,
		])
		.on_page_load(|webview, payload| {
			match payload.event() {
				tauri::webview::PageLoadEvent::Started => {
					log::info!("page load started: {}", payload.url());
					// A new page load discards the previous page (Astro
					// full-document navigation, reload): its capture belongs
					// to a dead page, so release the microphone and abandon
					// the audio - it must never be transcribed. No-op when
					// nothing is recording (every ordinary page load).
					voice::abandon_capture();
					// Likewise its generation and transcription: nobody is
					// left to receive them. (No state yet on the very first
					// load, which can precede setup.)
					if let Some(state) = webview.try_state::<AppState>() {
						commands::ai::abandon_page_work(&state);
					}
				}
				tauri::webview::PageLoadEvent::Finished => {
					log::info!("page load finished: {}", payload.url());
				}
			}
			// Dev-only diagnostic: surface webview JS errors in the window
			// title so a crashed page is diagnosable from the log instead
			// of being just a white rectangle. Debug hooks do not ship in
			// release builds.
			if cfg!(debug_assertions) {
				let _ = webview.eval(
					"window.addEventListener('error', function(e){ document.title = 'JSERR: ' + e.message; });\n\
					 window.addEventListener('unhandledrejection', function(e){ document.title = 'PROMISE-REJ: ' + e.reason; });",
				);
			}
		})
		.setup(setup)
		.on_window_event(|window, event| {
			match event {
				WindowEvent::CloseRequested { api, .. } => {
					let app = window.app_handle();
					// no state: startup failed and its error dialog is up
					let Some(state) = app.try_state::<AppState>() else {
						return;
					};
					// A desktop with nowhere to show the tray icon (stock
					// GNOME) is the tray-hidden case whatever the setting
					// says: hiding would strand the app, running and
					// unreachable.
					let quit_on_close = state
						.quit_on_close
						.load(std::sync::atomic::Ordering::Relaxed)
						|| app::tray_host_missing_now();
					if quit_on_close {
						// tray hidden: closing the window is the way out.
						// The close itself is held back so the page stays
						// alive long enough to flush its last autosave;
						// the helper hides the window and exits shortly.
						api.prevent_close();
						crate::app::quit_after_page_flush(app);
					} else {
						// Closing the window hides it to the tray so daily
						// reminders keep working; quit via the tray menu.
						// Deliberately NOT abandoning a capture here: the
						// page stays alive, so the recorder hook's timer
						// still fires and voice::MAX_CAPTURE_SECS caps the
						// buffer while the window is hidden.
						window.hide().ok();
						api.prevent_close();
						// tray hosts come and go (a shell extension): keep
						// the answer current for the next close
						#[cfg(target_os = "linux")]
						std::thread::spawn(app::refresh_tray_host);
					}
				}
				WindowEvent::Destroyed => {
					// The webview is gone for good, so its page can never
					// run cleanup JS: release the microphone and discard
					// the recording (never transcribed).
					voice::abandon_capture();
					if let Some(state) = window.try_state::<AppState>() {
						commands::ai::abandon_page_work(&state);
					}
				}
				_ => {}
			}
		})
		.build(tauri::generate_context!())
		.unwrap_or_else(|e| {
			// No app exists yet, so there is no window or dialog to show;
			// exit cleanly with the reason on stderr instead of panicking.
			eprintln!("error while building brainstory: {e}");
			std::process::exit(1);
		})
		.run(|app, event| match event {
			tauri::RunEvent::ExitRequested { code, api, .. } => {
				if code == Some(tauri::RESTART_EXIT_CODE) {
					// "Restart to update": cannot be held back; the Exit
					// that follows starts the app again
					app::note_restart_requested();
				} else if !app::quit_started() {
					// an exit nobody routed through the quit path: give
					// the page its chance to save first
					api.prevent_exit();
					app::quit_after_page_flush(app);
				}
			}
			// the Dock icon of an app whose window is hidden in the menu
			// bar: AppKit shows nothing by itself
			#[cfg(target_os = "macos")]
			tauri::RunEvent::Reopen { .. } => app::show_main_window(app),
			// Every exit that reaches the event loop's end (Cmd+Q from the
			// Dock, logout, a restart) funnels through here before AppKit
			// calls exit(); the tray's and the menu's Quit end in the same
			// function after waiting for the page. _exit() skips C++
			// static destructors, which abort on the vendored ggml
			// teardown.
			tauri::RunEvent::Exit => {
				// release the microphone on the way out
				voice::abandon_capture();
				crate::shutdown_and_exit(app);
			}
			_ => {}
		});
}

/// Open the database, quarantining a *corrupt* file instead of failing to
/// launch forever. The old file is kept for manual recovery, and its new
/// path is returned so the user can be told where it went. Any other
/// open failure (permissions, disk full, ...) surfaces as Err - renaming
/// the user's database away on a transient error would look like a
/// factory reset.
fn open_database(
	data_dir: &std::path::Path,
) -> Result<(db::Db, Option<std::path::PathBuf>), String> {
	let db_path = data_dir.join("brainstory.db");
	match db::Db::open(&db_path) {
		Ok(db) => Ok((db, None)),
		Err(db::OpenError::Sqlite(e)) if is_db_corruption(&e) => {
			log::error!("database is corrupt ({e}); quarantining it and starting fresh");
			let stamp = Timestamp::now().strftime("%Y%m%d-%H%M%S");
			let corrupt = data_dir.join(format!("brainstory.db.corrupt-{stamp}"));
			if let Err(rename_err) = std::fs::rename(&db_path, &corrupt) {
				log::error!("failed to quarantine the corrupt database: {rename_err}");
			}
			// move WAL sidecars along with it so the fresh DB starts clean.
			// SQLite names them <db>-wal / <db>-shm (not <stem>.wal), and
			// with_extension would also mangle the quarantine stamp.
			for suffix in ["-wal", "-shm"] {
				let _ = std::fs::rename(
					append_file_suffix(&db_path, suffix),
					append_file_suffix(&corrupt, suffix),
				);
			}
			db::Db::open(&db_path)
				.map(|db| (db, Some(corrupt)))
				.map_err(|e| {
					format!(
						"the database was quarantined as corrupt, but a fresh database could not be created either: {e}"
					)
				})
		}
		Err(e) => Err(format!("could not open the database: {e}")),
	}
}

/// `path` with `suffix` appended to its file name
/// (`dir/brainstory.db` + `-wal` -> `dir/brainstory.db-wal`).
fn append_file_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
	let mut name = path
		.file_name()
		.map(|n| n.to_os_string())
		.unwrap_or_default();
	name.push(suffix);
	path.with_file_name(name)
}

/// True only for errors that actually indicate a corrupt/unreadable file -
/// not for transient failures like SQLITE_BUSY or a full disk.
fn is_db_corruption(e: &rusqlite::Error) -> bool {
	use rusqlite::ffi::ErrorCode;
	matches!(
		e.sqlite_error_code(),
		Some(ErrorCode::DatabaseCorrupt) | Some(ErrorCode::NotADatabase)
	)
}

#[cfg(test)]
mod tests {
	use super::open_database;

	#[test]
	fn open_database_quarantines_corrupt_file_and_sidecars() {
		let temp = tempfile::tempdir().expect("tempdir");
		let dir = temp.path().to_path_buf();
		let db_path = dir.join("brainstory.db");
		// a real WAL-mode database truncated mid-page opens with
		// SQLITE_CORRUPT (not NOTADB), so the quarantine path runs
		{
			let conn = rusqlite::Connection::open(&db_path).unwrap();
			conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(a);")
				.unwrap();
		}
		let data = std::fs::read(&db_path).unwrap();
		assert!(data.len() > 512, "expected a multi-page database");
		std::fs::write(&db_path, &data[..512]).unwrap();
		let marker = b"STALE SIDECAR MARKER";
		std::fs::write(dir.join("brainstory.db-wal"), marker).unwrap();
		std::fs::write(dir.join("brainstory.db-shm"), marker).unwrap();

		let (db, quarantined) =
			open_database(&dir).expect("quarantine the corrupt file and start fresh");
		drop(db);
		// the caller is told where the old file went (it tells the user)
		let quarantined = quarantined.expect("a quarantine must be reported");
		assert!(quarantined.is_file(), "the reported file exists");
		assert!(quarantined
			.file_name()
			.is_some_and(|n| n.to_string_lossy().starts_with("brainstory.db.corrupt-")));

		// a fresh database exists at the canonical path
		assert!(db_path.is_file(), "a fresh brainstory.db must exist");

		// the corrupt main file moved to a stamped quarantine name
		let names: Vec<String> = std::fs::read_dir(&dir)
			.unwrap()
			.filter_map(|e| e.ok())
			.map(|e| e.file_name().to_string_lossy().into_owned())
			.collect();
		assert!(
			names
				.iter()
				.any(|n| n.starts_with("brainstory.db.corrupt-")),
			"quarantined main file present: {names:?}"
		);

		// Stale sidecar content must never survive next to the fresh
		// database, whichever mechanism removed it (SQLite's own
		// close-time cleanup during the failed open, or the quarantine
		// renames that run when that best-effort cleanup fails - locked
		// files, Windows, ...). A fresh brainstory.db-wal may exist, but
		// it must not contain the old bytes.
		for entry in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
			let bytes = std::fs::read(entry.path()).unwrap();
			assert!(
				!bytes.windows(marker.len()).any(|w| w == marker),
				"stale sidecar content survived in {}",
				entry.path().display()
			);
		}
	}

	#[test]
	fn a_healthy_database_reports_no_quarantine() {
		let temp = tempfile::tempdir().expect("tempdir");
		let (_db, quarantined) = open_database(temp.path()).expect("open a fresh database");
		assert_eq!(quarantined, None);
	}

	#[test]
	fn only_a_model_this_launch_would_load_again_is_suspect() {
		use super::load_guard::Marker;
		use crate::models::loader::{LlmPlan, LoadPlan, WhisperPlan};
		let left = Marker {
			llm: Some("gemma".into()),
			stt: Some("whisper-small".into()),
		};
		let plan = |whisper, llm| LoadPlan {
			whisper,
			stt_status: None,
			llm,
		};
		// the same models are about to load again: both are skipped
		assert_eq!(
			super::suspect_loads(
				&left,
				&plan(WhisperPlan::Load("whisper-small"), LlmPlan::Load("gemma"))
			),
			left
		);
		// another model, an external endpoint or nothing to load: the
		// leftover record says nothing about this launch
		assert!(super::suspect_loads(
			&left,
			&plan(WhisperPlan::Load("whisper-tiny"), LlmPlan::Load("qwen"))
		)
		.is_empty());
		assert!(
			super::suspect_loads(&left, &plan(WhisperPlan::Unload, LlmPlan::External)).is_empty()
		);
		assert!(
			super::suspect_loads(&left, &plan(WhisperPlan::Missing, LlmPlan::Missing)).is_empty()
		);
		// a clean previous run leaves nothing to suspect
		assert!(super::suspect_loads(
			&Marker::default(),
			&plan(WhisperPlan::Load("whisper-small"), LlmPlan::Load("gemma"))
		)
		.is_empty());
	}

	#[test]
	fn append_file_suffix_builds_sqlite_sidecar_names() {
		let dir = std::path::Path::new("/tmp");
		let db = dir.join("brainstory.db");
		// SQLite sidecars append to the full file name; with_extension
		// would produce brainstory.wal instead of brainstory.db-wal
		assert_eq!(
			super::append_file_suffix(&db, "-wal"),
			dir.join("brainstory.db-wal")
		);
		assert_eq!(
			super::append_file_suffix(&db, "-shm"),
			dir.join("brainstory.db-shm")
		);
		// the quarantine stamp must survive too (with_extension would
		// collapse brainstory.db.corrupt-STAMP-wal to brainstory.db.wal)
		let stamped = dir.join("brainstory.db.corrupt-20260101-000000");
		assert_eq!(
			super::append_file_suffix(&stamped, "-wal"),
			dir.join("brainstory.db.corrupt-20260101-000000-wal")
		);
	}
}
