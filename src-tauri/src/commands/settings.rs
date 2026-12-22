use tauri::Manager;

use crate::commands::{run_blocking, run_blocking_write};
use crate::db::DEFAULT_LOG_QUESTIONS;
use crate::keys;
use crate::models::AiSettingsResponse;
use crate::types::{
	AppPresence, LogSettingsItem, NotificationSettingsItem, UpdatesSettings, UserSettings,
	UserSettingsUser,
};
use crate::AppState;

#[tauri::command]
pub async fn get_user_settings(app: tauri::AppHandle) -> Result<UserSettings, String> {
	run_blocking("get user settings", move || {
		let state = app.state::<AppState>();
		let name = state
			.db
			.get_setting(keys::setting::USER_NAME)
			.filter(|s| !s.is_empty());
		let timezone = state
			.db
			.get_setting(keys::setting::USER_TIMEZONE)
			.filter(|s| !s.is_empty());
		let reminder_enabled = state
			.db
			.get_setting(keys::setting::REMINDER_ENABLED)
			.map(|v| v == "true")
			.unwrap_or(false);
		let reminder_time = state
			.db
			.get_setting(keys::setting::REMINDER_TIME)
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| DEFAULT_REMINDER_TIME.into());
		let presence = AppPresence {
			dock: state
				.db
				.get_setting(keys::setting::SHOW_IN_DOCK)
				.map(|v| v == "true")
				.unwrap_or(true),
			tray: state
				.db
				.get_setting(keys::setting::SHOW_IN_TRAY)
				.map(|v| v == "true")
				.unwrap_or(true),
		};

		let enabled_ids = crate::commands::data::enabled_log_ids(&state);
		let log: Vec<LogSettingsItem> = DEFAULT_LOG_QUESTIONS
			.iter()
			.map(|(id, text, label)| LogSettingsItem {
				id: *id,
				label: label.to_string(),
				text: text.to_string(),
				enabled: enabled_ids.contains(id),
			})
			.collect();

		let notifications = vec![NotificationSettingsItem {
			title: "Daily intention reminder".to_string(),
			description: Some(
				"A daily system notification reminding you to set your intention and think out loud."
					.to_string(),
			),
			value: Some(reminder_time),
			value_type: "time".to_string(),
			enabled: reminder_enabled,
		}];

		Ok(UserSettings {
			user: UserSettingsUser { name, timezone },
			log,
			notifications,
			presence,
			updates: UpdatesSettings {
				enabled: updates_enabled(&state),
			},
			// a shortcut this session cannot deliver is not "on", whatever
			// the (default-on) setting says
			quick_capture: crate::quick_capture_enabled(&state.db)
				&& quick_capture_unsupported().is_none(),
		})
	})
	.await
}

/// Strictly parse a "HH:MM" reminder time, also accepting the
/// "HH:MM:SS" the settings page's time picker sends (and that early
/// builds stored verbatim); seconds are validated, then ignored. Single
/// source of truth for the format: the settings form validates with it
/// and the reminder loop parses with it, so the two can never disagree
/// on what counts as a valid time.
pub(crate) fn parse_hhmm(value: &str) -> Option<(u32, u32)> {
	// exactly two ASCII digits: u32::from_str alone would also take "+9"
	let two_digits = |field: &str, max: u32| -> Option<u32> {
		if field.len() != 2 || !field.bytes().all(|b| b.is_ascii_digit()) {
			return None;
		}
		field.parse::<u32>().ok().filter(|v| *v <= max)
	};
	let mut parts = value.split(':');
	let (Some(hours), Some(minutes)) = (parts.next(), parts.next()) else {
		return None;
	};
	match (parts.next(), parts.next()) {
		(None, _) => {}
		(Some(seconds), None) => {
			two_digits(seconds, 59)?;
		}
		_ => return None,
	}
	Some((two_digits(hours, 23)?, two_digits(minutes, 59)?))
}

/// The canonical stored form of a valid reminder time ("HH:MM").
fn normalize_reminder_time(value: &str) -> Option<String> {
	parse_hhmm(value).map(|(h, m)| format!("{h:02}:{m:02}"))
}

/// The validated writes of one save_user_settings call, plus what changed
/// for the side effects that run after persisting.
#[derive(Debug, Default)]
struct UserSettingsUpdate {
	kv: Vec<(&'static str, String)>,
	reminder_enabled_after: Option<bool>,
	time_changed: bool,
	timezone_changed: bool,
}

/// Whether this save must re-arm the reminder scheduler: a reminder
/// field (enabled/time, as before) OR the timezone - the daily boundary
/// and the due instant both move with the zone.
fn wakes_scheduler(update: &UserSettingsUpdate) -> bool {
	update.reminder_enabled_after.is_some() || update.time_changed || update.timezone_changed
}

/// Validate the whole form and persist it in ONE transaction: an invalid
/// field (or a failed write) persists nothing, never half the form.
fn persist_user_settings(
	db: &crate::db::Db,
	user: Option<&serde_json::Value>,
	enabled_log_question_ids: Option<&[i64]>,
	notifications: Option<&[serde_json::Value]>,
) -> Result<UserSettingsUpdate, String> {
	let mut update = collect_user_settings(user, enabled_log_question_ids, notifications)?;
	// A save that turns the reminder on, moves its time or moves the
	// zone re-decides whether today still counts as handled, in the same
	// transaction as the change itself (see `reminder_last_fired_after`).
	let in_batch = |wanted: &str| {
		update
			.kv
			.iter()
			.find(|(key, _)| *key == wanted)
			.map(|(_, value)| value.clone())
	};
	let was_enabled = db
		.get_setting(keys::setting::REMINDER_ENABLED)
		.map(|v| v == "true")
		.unwrap_or(false);
	if update.reminder_enabled_after.unwrap_or(was_enabled) {
		let time_in_batch = in_batch(keys::setting::REMINDER_TIME);
		let zone_in_batch = in_batch(keys::setting::USER_TIMEZONE);
		// the form re-sends unchanged fields: only a real change counts
		let stored_time = db
			.get_setting(keys::setting::REMINDER_TIME)
			.and_then(|stored| normalize_reminder_time(&stored))
			.unwrap_or_else(|| DEFAULT_REMINDER_TIME.into());
		let time_moved = time_in_batch
			.as_deref()
			.is_some_and(|time| time != stored_time);
		let stored_zone = db
			.get_setting(keys::setting::USER_TIMEZONE)
			.unwrap_or_default();
		let zone_moved = zone_in_batch
			.as_deref()
			.is_some_and(|zone| zone != stored_zone);
		// today's date when the (new) reminder time has already passed.
		// A zone arriving in this save is not active yet, so the clock is
		// read in it directly.
		let handled_today = match zone_in_batch.as_deref().filter(|_| zone_moved) {
			None => crate::reminders::initial_last_fired_for_enable(db, time_in_batch.as_deref()),
			Some(zone) => {
				let (hour, minute) =
					parse_hhmm(time_in_batch.as_deref().unwrap_or(&stored_time)).unwrap_or((9, 0));
				crate::reminders::decide_initial_last_fired(
					crate::reminders::wall_clock(
						crate::db::parse_zone(zone),
						&jiff::Timestamp::now(),
					),
					hour,
					minute,
				)
			}
		};
		if let Some(last_fired) =
			reminder_last_fired_after(!was_enabled, time_moved, zone_moved, handled_today)
		{
			update
				.kv
				.push((keys::setting::REMINDER_LAST_FIRED, last_fired));
		}
	}
	if !update.kv.is_empty() {
		db.set_settings(&update.kv)?;
	}
	Ok(update)
}

/// The reminder time a fresh install uses until one is saved.
const DEFAULT_REMINDER_TIME: &str = "09:00";

/// What `reminder_last_fired` must become when a save (or the tray
/// toggle, see `reminders::record_enabled`) leaves the reminder enabled, or None to leave the row alone. `handled_today` is
/// today's date when the reminder time in force after the save has
/// already passed (None while it is still ahead).
///
/// - Turned on, or its time moved: a time already past must not fire the
///   moment the save lands, so today is marked handled; a time still
///   ahead must fire today, so an earlier "handled today" mark (from the
///   old time, or from enabling after it) is cleared.
/// - Only the zone moved: a time already past in the new zone is marked
///   handled for the same reason, but an existing mark is kept - today's
///   reminder may really have fired, and must not fire a second time
///   because the wall clock was moved back.
pub(crate) fn reminder_last_fired_after(
	turned_on: bool,
	time_moved: bool,
	zone_moved: bool,
	handled_today: Option<String>,
) -> Option<String> {
	if turned_on || time_moved {
		Some(handled_today.unwrap_or_default())
	} else if zone_moved {
		handled_today
	} else {
		None
	}
}

fn collect_user_settings(
	user: Option<&serde_json::Value>,
	enabled_log_question_ids: Option<&[i64]>,
	notifications: Option<&[serde_json::Value]>,
) -> Result<UserSettingsUpdate, String> {
	let mut kv: Vec<(&'static str, String)> = Vec::new();
	let mut timezone_changed = false;
	if let Some(user) = user {
		if let Some(name) = user["name"].as_str() {
			kv.push((keys::setting::USER_NAME, name.to_string()));
		}
		if let Some(timezone) = user["timezone"].as_str() {
			// A non-empty zone must name a zone this build's embedded
			// tz database knows, or day boundaries and reminders would
			// silently follow the OS zone instead of the saved value.
			// Empty stays allowed (= follow the OS zone).
			if !timezone.is_empty() && crate::db::parse_zone(timezone).is_none() {
				return Err(format!(
					"invalid timezone '{timezone}' (expected an IANA zone name like Europe/Berlin, or empty to follow this computer's zone)"
				));
			}
			kv.push((keys::setting::USER_TIMEZONE, timezone.to_string()));
			timezone_changed = true;
		}
	}

	if let Some(ids) = enabled_log_question_ids {
		let mut ids: Vec<i64> = ids
			.iter()
			.copied()
			.filter(|id| DEFAULT_LOG_QUESTIONS.iter().any(|(qid, _, _)| qid == id))
			.collect();
		ids.sort();
		ids.dedup();
		if ids.is_empty() {
			return Err("at least one log question must be enabled".into());
		}
		kv.push((
			keys::setting::ENABLED_LOG_QUESTION_IDS,
			serde_json::to_string(&ids).expect("serializing Vec<i64> cannot fail"),
		));
	}

	let mut reminder_enabled_after: Option<bool> = None;
	let mut time_changed = false;
	if let Some(notifications) = notifications {
		for notification in notifications {
			let title = notification["title"].as_str().unwrap_or("");
			if title == "Daily intention reminder" {
				if let Some(value) = notification["value"].as_str() {
					let Some(time) = normalize_reminder_time(value) else {
						return Err(format!("invalid reminder time '{value}' (expected HH:MM)"));
					};
					kv.push((keys::setting::REMINDER_TIME, time));
					time_changed = true;
				}
				if let Some(enabled) = notification["enabled"].as_bool() {
					kv.push((
						keys::setting::REMINDER_ENABLED,
						if enabled {
							"true".into()
						} else {
							"false".into()
						},
					));
					reminder_enabled_after = Some(enabled);
				}
			}
		}
	}

	Ok(UserSettingsUpdate {
		kv,
		reminder_enabled_after,
		time_changed,
		timezone_changed,
	})
}

#[tauri::command]
pub async fn save_user_settings(
	app: tauri::AppHandle,
	user: Option<serde_json::Value>,
	enabled_log_question_ids: Option<Vec<i64>>,
	notifications: Option<Vec<serde_json::Value>>,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "save user settings", move |state| {
		// Side effects only run once the whole form is persisted.
		let update = persist_user_settings(
			&state.db,
			user.as_ref(),
			enabled_log_question_ids.as_deref(),
			notifications.as_deref(),
		)?;
		if let Some(enabled) = update.reminder_enabled_after {
			// keep the tray menu checkmark in sync with the persisted setting
			crate::sync_tray_reminder_check(enabled);
		}
		if wakes_scheduler(&update) {
			// wake the scheduler so a new time/state/zone applies immediately
			crate::reminders::notify_settings_changed();
		}

		Ok(serde_json::json!({ "id": "settings" }))
	})
	.await
}

#[tauri::command]
pub async fn get_ai_settings(
	app: tauri::AppHandle,
	retry_keychain: Option<bool>,
) -> Result<AiSettingsResponse, String> {
	// AiSettings::load does keychain reads; keep them off the main thread
	tauri::async_runtime::spawn_blocking(move || {
		let state = app.state::<AppState>();
		// Secrets are never echoed to the webview: the response carries
		// "is one stored" flags plus masked hints (see ipc_response).
		// `retry_keychain` is the "Try again" beside the keychain warning.
		let settings = if retry_keychain.unwrap_or(false) {
			state.ai_settings_retrying_keychain()
		} else {
			state.ai_settings()
		};
		Ok(settings.ipc_response())
	})
	.await
	.map_err(|e| format!("ai settings task failed: {e}"))?
}

#[tauri::command]
pub async fn save_ai_settings(app: tauri::AppHandle, ai: serde_json::Value) -> Result<(), String> {
	// keychain reads/writes plus the settings-row write are blocking work
	// (and write-guarded: a save must refuse once shutdown began)
	let work_app = app.clone();
	run_blocking_write(app, "save ai settings", move |state| {
		// A stored API key must not silently start traveling to a different
		// server because this call changed the URL setting: make the person
		// confirm first (so a compromised webview cannot repoint a saved
		// key at a host of its choosing).
		let current = state.ai_settings();
		if let Some(target) = crate::models::secret_host_change(&current, &ai) {
			use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
			let confirmed = work_app
				.dialog()
				// `target` names every endpoint this save repoints, so
				// nothing is saved that the person did not see
				.message(format!(
					"Your saved API key or access token would be sent to {target}.\n\nSave this change?"
				))
				.title("Change AI endpoint")
				.buttons(MessageDialogButtons::OkCancelCustom(
					"Save".into(),
					"Cancel".into(),
				))
				.blocking_show();
			if !confirmed {
				return Err("change was not saved (the new server was not confirmed)".into());
			}
		}
		save_and_load(state, &ai, |settings, generation| {
			crate::spawn_model_loader(work_app.clone(), settings, generation);
		})
	})
	.await
}

/// Persist an AI settings update and hand what was committed to
/// `start_loader`, which activates the models that are ready to go with
/// it.
///
/// One critical section covers read-latest, apply and persist, so a
/// concurrent writer (model activation, another save) can never be
/// overwritten by a stale full snapshot. The loader is started only
/// after the mutation committed, never under its lock; the generation is
/// the pair of the settings snapshot: the loader treats any later
/// generation as newer and lets that run own the outcome.
///
/// A save can fail at a secret after its settings row committed. That
/// routing IS live, so the loader runs for it before the failure is
/// reported - otherwise chats would keep failing on a local model nobody
/// loads until the next save.
fn save_and_load(
	state: &AppState,
	ai: &serde_json::Value,
	start_loader: impl FnOnce(crate::models::AiSettings, u64),
) -> Result<(), String> {
	let (committed, outcome) = match state.mutate_ai_settings_reporting(|s| s.apply_updates(ai)) {
		Ok(committed) => (Some(committed), Ok(())),
		Err(failure) => (failure.committed.map(|live| *live), Err(failure.message)),
	};
	if let Some((settings, generation)) = committed {
		start_loader(settings, generation);
	}
	outcome
}

#[tauri::command]
pub async fn test_llm_endpoint(
	app: tauri::AppHandle,
	api_key: Option<String>,
) -> Result<String, String> {
	// keychain reads are blocking: keep them off the async workers
	let settings =
		tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().ai_settings())
			.await
			.map_err(|e| format!("read ai settings task failed: {e}"))?;
	if settings.ext_llm_base_url.is_empty() {
		return Err("no external LLM endpoint configured".into());
	}
	crate::models::validate_endpoint_url(&settings.ext_llm_base_url)
		.map_err(|e| format!("invalid endpoint URL: {e}"))?;
	// A user-typed key wins over the stored one: Test can validate a
	// candidate before it is ever saved, without sending the stored
	// secret to a freshly configured host.
	let candidate_key = api_key.filter(|key| !key.trim().is_empty());
	let client = crate::llm::ExternalLlm::from_settings(&settings, candidate_key.as_deref())?;
	let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let mut got_any = false;
	let (output, _, _) = client
		.generate(
			"You are a helpful assistant.",
			&[crate::types::ChatMessage {
				role: "user".into(),
				content: "Say OK".into(),
			}],
			None,
			&cancel,
			16,
			None,
			|_| got_any = true,
		)
		.await?;
	if output.trim().is_empty() && !got_any {
		return Err("endpoint responded with an empty reply".into());
	}
	if !settings.uses_external_llm() {
		return Ok(format!(
			"endpoint OK ({}) - but chats still use the local model. Turn on 'Use external LLM endpoint' above to route chats here.",
			settings.ext_llm_base_url
		));
	}
	Ok(format!("endpoint OK ({})", settings.ext_llm_base_url))
}

#[tauri::command]
pub async fn test_stt_endpoint(
	app: tauri::AppHandle,
	api_key: Option<String>,
) -> Result<String, String> {
	// keychain reads are blocking: keep them off the async workers
	let settings =
		tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().ai_settings())
			.await
			.map_err(|e| format!("read ai settings task failed: {e}"))?;
	if settings.ext_stt_base_url.is_empty() {
		return Err("no external STT endpoint configured".into());
	}
	// A user-typed key wins over the stored one (see test_llm_endpoint).
	let candidate_key = api_key.filter(|key| !key.trim().is_empty());
	// 0.5 s of silence is enough to validate auth + routing.
	let silence = vec![0.0f32; 8000];
	let wav = crate::voice::encode_wav_16k(&silence)?;
	let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let _ = crate::stt::transcribe_external(
		&settings.ext_stt_base_url,
		candidate_key
			.as_deref()
			.unwrap_or(&settings.ext_stt_api_key),
		&settings.ext_stt_model,
		wav,
		&cancel,
	)
	.await?;
	if !settings.uses_external_stt() {
		return Ok(format!(
			"endpoint OK ({}) - but transcription still runs on this computer. Turn on 'Use external STT endpoint' to send it here.",
			settings.ext_stt_base_url
		));
	}
	Ok(format!("endpoint OK ({})", settings.ext_stt_base_url))
}

/// Toggle dock / menu-bar (tray) icon visibility. Applied immediately and
/// persisted for future launches.
#[tauri::command]
pub async fn set_app_presence(app: tauri::AppHandle, dock: bool, tray: bool) -> Result<(), String> {
	if !dock && !tray {
		return Err(
			"Brainstory can't be hidden from both the Dock and the menu bar - keep at least one visible."
				.into(),
		);
	}
	// both keys in ONE transaction, off the main thread (a sync command
	// blocks the UI for the whole busy_timeout behind a big write)
	let handle = app.app_handle().clone();
	run_blocking_write(handle.clone(), "set app presence", move |state| {
		state.db.set_settings(&[
			(
				keys::setting::SHOW_IN_DOCK,
				if dock {
					"true".to_string()
				} else {
					"false".to_string()
				},
			),
			(
				keys::setting::SHOW_IN_TRAY,
				if tray {
					"true".to_string()
				} else {
					"false".to_string()
				},
			),
		])
	})
	.await?;
	// the visibility change itself touches AppKit: hop to the main thread
	app.run_on_main_thread(move || crate::apply_presence(&handle, dock, tray))
		.map_err(|e| format!("failed to apply the visibility change: {e}"))?;
	Ok(())
}

/// Why a global shortcut cannot work in a Linux session with these
/// environment values, if it cannot. The shortcut backend on Linux is
/// X11-only, and it reports success in both failing cases: under Wayland
/// the key grab lands on XWayland and only sees keys while an X11 window
/// has the focus, and without any X display its worker exits while
/// `register` still returns Ok. Pure, for tests.
fn linux_shortcut_blocker(
	session_type: Option<&str>,
	wayland_display: Option<&str>,
	x_display: Option<&str>,
) -> Option<&'static str> {
	let set = |value: Option<&str>| value.is_some_and(|v| !v.trim().is_empty());
	let wayland = set(wayland_display)
		|| session_type.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("wayland"));
	if wayland {
		return Some(
			"The quick capture shortcut is not available in a Wayland session: apps cannot register global shortcuts there. Use New Idea in the tray menu, or add a keyboard shortcut for Brainstory in your desktop's settings.",
		);
	}
	if !set(x_display) {
		return Some(
			"The quick capture shortcut is not available in this session: no X11 display was found to register it on. Use New Idea in the tray menu instead.",
		);
	}
	None
}

/// Why the global quick capture shortcut cannot work in the session this
/// process runs in, or None when it can be registered. Always None on
/// macOS and Windows. Callers that register the shortcut (here, and at
/// startup) check this first, because on Linux the registration itself
/// never reports the failure.
pub(crate) fn quick_capture_unsupported() -> Option<&'static str> {
	if !cfg!(target_os = "linux") {
		return None;
	}
	let var = |name: &str| std::env::var(name).ok();
	linux_shortcut_blocker(
		var("XDG_SESSION_TYPE").as_deref(),
		var("WAYLAND_DISPLAY").as_deref(),
		var("DISPLAY").as_deref(),
	)
}

/// Enable or release the global quick capture shortcut. Registering can
/// fail when another app already owns the combination, or when the
/// session cannot deliver global shortcuts at all (Linux under Wayland);
/// that failure is surfaced and the setting is left alone, instead of
/// pretending the shortcut exists.
#[tauri::command]
pub async fn set_quick_capture_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
	let work_app = app.clone();
	run_blocking_write(app, "set quick capture", move |state| {
		use tauri_plugin_global_shortcut::GlobalShortcutExt;
		if enabled {
			if let Some(reason) = quick_capture_unsupported() {
				return Err(reason.into());
			}
			work_app
				.global_shortcut()
				.register(crate::QUICK_CAPTURE_SHORTCUT)
				.map_err(|e| {
					format!(
						"Couldn't register the quick capture shortcut - another app may already use it ({e})"
					)
				})?;
		} else {
			// releasing something that is not registered is a no-op
			let _ = work_app
				.global_shortcut()
				.unregister(crate::QUICK_CAPTURE_SHORTCUT);
		}
		state.db.set_setting(
			keys::setting::QUICK_CAPTURE_ENABLED,
			if enabled { "true" } else { "false" },
		)
	})
	.await
}

/// Automatic update checks are on unless the user turned them off.
pub(crate) fn updates_enabled(state: &AppState) -> bool {
	state
		.db
		.get_setting(keys::setting::UPDATES_ENABLED)
		.map(|v| v == "true")
		.unwrap_or(true)
}

fn store_updates_enabled(state: &AppState, enabled: bool) -> Result<(), String> {
	state.db.set_setting(
		keys::setting::UPDATES_ENABLED,
		if enabled { "true" } else { "false" },
	)
}

/// Cheap read for the updater banner, which checks it before every
/// (throttled) update check.
#[tauri::command]
pub async fn get_updates_enabled(app: tauri::AppHandle) -> Result<bool, String> {
	run_blocking("get updates enabled", move || {
		let state = app.state::<AppState>();
		Ok(updates_enabled(&state))
	})
	.await
}

/// Opt in to / out of automatic update checks.
#[tauri::command]
pub async fn set_updates_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
	run_blocking_write(app, "set updates enabled", move |state| {
		store_updates_enabled(state, enabled)
	})
	.await
}

#[cfg(test)]
mod save_and_load_tests {
	use super::save_and_load;
	use crate::models::{AppState, LlmMode};

	#[test]
	fn a_save_that_fails_at_a_secret_still_loads_the_committed_routing() {
		let dir = tempfile::tempdir().expect("tempdir");
		let db_path = dir.path().join("t.db");
		let db = crate::db::Db::open(&db_path).expect("db");
		let state = AppState::new(db, dir.path().to_path_buf());
		let mut loads = Vec::new();
		save_and_load(
			&state,
			&serde_json::json!({
				"llmMode": "external",
				"extLlmBaseUrl": "http://localhost:1234/v1",
			}),
			|settings, generation| loads.push((settings.llm_mode, generation)),
		)
		.expect("start in external mode");
		// the key's own write is refused, after the settings row
		rusqlite::Connection::open(&db_path)
			.expect("open")
			.execute_batch(&format!(
				"CREATE TRIGGER refuse BEFORE INSERT ON settings WHEN NEW.key = '{}'
				 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
				crate::secrets::Secret::ExtLlmApiKey.store_key()
			))
			.expect("trigger");

		save_and_load(
			&state,
			&serde_json::json!({ "llmMode": "local", "extLlmApiKey": "fake-test-key" }),
			|settings, generation| loads.push((settings.llm_mode, generation)),
		)
		.expect_err("the failure is still reported");
		assert_eq!(
			loads,
			vec![(LlmMode::External, 1), (LlmMode::Local, 2)],
			"the committed local mode got its loader run"
		);

		// an update that commits nothing starts nothing
		save_and_load(
			&state,
			&serde_json::json!({ "llmMode": "nonsense" }),
			|settings, generation| loads.push((settings.llm_mode, generation)),
		)
		.expect_err("rejected");
		assert_eq!(loads.len(), 2);
	}
}

#[cfg(test)]
mod updates_tests {
	use super::{store_updates_enabled, updates_enabled};
	use crate::AppState;

	fn state() -> (AppState, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("make models dir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		(AppState::new(db, dir.path().to_path_buf()), dir)
	}

	#[test]
	fn quick_capture_is_on_by_default_and_can_be_released() {
		let (state, _dir) = state();
		assert!(crate::quick_capture_enabled(&state.db));
		state
			.db
			.set_setting(crate::keys::setting::QUICK_CAPTURE_ENABLED, "false")
			.expect("store");
		assert!(!crate::quick_capture_enabled(&state.db));
	}

	#[test]
	fn a_wayland_or_display_less_session_cannot_take_the_global_shortcut() {
		use super::linux_shortcut_blocker as blocker;
		// a plain X11 session can
		assert_eq!(blocker(Some("x11"), None, Some(":0")), None);
		assert_eq!(blocker(None, Some(""), Some(":1")), None);
		// Wayland, by either sign - even with XWayland's DISPLAY set
		for (session, wayland) in [
			(Some("wayland"), Some("wayland-0")),
			(Some("Wayland"), None),
			(None, Some("wayland-0")),
			(Some("x11"), Some("wayland-1")),
		] {
			let reason =
				blocker(session, wayland, Some(":0")).expect("a Wayland session must be reported");
			assert!(reason.contains("Wayland"), "{reason}");
			assert!(
				reason.contains("tray"),
				"names the working alternative: {reason}"
			);
		}
		// no display at all (tty, headless): the backend's worker is dead
		let reason = blocker(Some("tty"), None, None).expect("no display");
		assert!(reason.contains("X11"), "{reason}");
		assert!(blocker(None, None, Some(" ")).is_some());
	}

	#[test]
	fn updates_are_enabled_by_default() {
		let (state, _dir) = state();
		assert!(updates_enabled(&state));
	}

	#[test]
	fn updates_enabled_round_trips() {
		let (state, _dir) = state();
		store_updates_enabled(&state, false).expect("store false");
		assert!(!updates_enabled(&state));
		store_updates_enabled(&state, true).expect("store true");
		assert!(updates_enabled(&state));
	}
}

#[cfg(test)]
mod tests {
	use super::persist_user_settings;
	use crate::keys::setting;
	use serde_json::json;

	fn temp_db() -> (crate::db::Db, std::path::PathBuf, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("settings.db");
		(crate::db::Db::open(&path).expect("open"), path, dir)
	}

	fn reminder(value: &str) -> Vec<serde_json::Value> {
		vec![json!({ "title": "Daily intention reminder", "value": value, "enabled": true })]
	}

	#[test]
	fn an_invalid_field_persists_nothing_from_the_batch() {
		let (db, _path, _dir) = temp_db();
		let err = persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada" })),
			Some(&[1, 2]),
			Some(&reminder("25:00")),
		)
		.expect_err("an invalid reminder time rejects the whole form");
		assert!(err.contains("invalid reminder time"), "unexpected: {err}");
		for key in [
			setting::USER_NAME,
			setting::ENABLED_LOG_QUESTION_IDS,
			setting::REMINDER_TIME,
			setting::REMINDER_ENABLED,
		] {
			assert_eq!(
				db.get_setting(key),
				None,
				"{key} leaked from a rejected form"
			);
		}
	}

	#[test]
	fn a_failed_write_rolls_back_the_whole_batch() {
		let (db, path, _dir) = temp_db();
		{
			// the reminder row's write fails after the name row was written
			let conn = rusqlite::Connection::open(&path).unwrap();
			conn.execute_batch(
				"CREATE TRIGGER fail_reminder BEFORE INSERT ON settings
				 WHEN NEW.key = 'reminder_time'
				 BEGIN SELECT RAISE(ABORT, 'disk on fire'); END;",
			)
			.unwrap();
		}
		let err = persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada" })),
			None,
			Some(&reminder("08:00")),
		)
		.expect_err("the failing write surfaces");
		assert!(err.contains("disk on fire"), "unexpected: {err}");
		assert_eq!(
			db.get_setting(setting::USER_NAME),
			None,
			"the name written before the failure is rolled back"
		);
	}

	#[test]
	fn the_time_pickers_hh_mm_ss_value_saves_as_hh_mm() {
		// NotificationsCard sends `${hour}:00:00`; that is the only shape
		// the settings page ever produces, so it must save
		let (db, _path, _dir) = temp_db();
		persist_user_settings(&db, None, None, Some(&reminder("14:00:00")))
			.expect("the frontend's own format is valid");
		assert_eq!(
			db.get_setting(setting::REMINDER_TIME).as_deref(),
			Some("14:00"),
			"stored normalized"
		);
		// rows saved that way by early builds keep firing at their hour
		assert_eq!(super::parse_hhmm("13:00:00"), Some((13, 0)));
		assert_eq!(super::parse_hhmm("13:00:60"), None);
		assert_eq!(super::parse_hhmm("13:00:00:00"), None);
	}

	#[test]
	fn reminder_times_need_two_plain_digits_per_field() {
		use super::parse_hhmm;
		for valid in ["00:00", "09:05", "23:59", "12:00:00"] {
			assert!(parse_hhmm(valid).is_some(), "{valid:?} must parse");
		}
		// u32::from_str accepts a leading '+', and the hour had no length
		// check: none of these is what the time picker ever produces
		for invalid in [
			"9:00", "+9:00", "+09:00", "12:+5", "09:00:+1", "009:00", "09:0", " 9:00", "",
		] {
			assert_eq!(parse_hhmm(invalid), None, "{invalid:?} must be rejected");
		}
	}

	/// A reminder time that is still ahead of the local clock, or None in
	/// the last minutes of the day (when no such time exists).
	fn a_time_still_ahead() -> Option<&'static str> {
		let now = crate::reminders::wall_clock(None, &jiff::Timestamp::now());
		(now.hour() < 23 || now.minute() < 58).then_some("23:59")
	}

	fn today() -> String {
		crate::reminders::wall_clock(None, &jiff::Timestamp::now())
			.date()
			.to_string()
	}

	fn time_only(value: &str) -> Vec<serde_json::Value> {
		vec![json!({ "title": "Daily intention reminder", "value": value })]
	}

	#[test]
	fn last_fired_follows_the_rule_for_each_kind_of_change() {
		use super::reminder_last_fired_after as decide;
		let today = || Some("2026-09-30".to_string());
		// turned on / time moved: past -> handled, ahead -> cleared
		assert_eq!(decide(true, false, false, today()), today());
		assert_eq!(decide(true, false, false, None), Some(String::new()));
		assert_eq!(decide(false, true, false, today()), today());
		assert_eq!(decide(false, true, false, None), Some(String::new()));
		// zone only: past -> handled, ahead -> an existing mark is kept
		assert_eq!(decide(false, false, true, today()), today());
		assert_eq!(decide(false, false, true, None), None);
		// nothing relevant changed: untouched
		assert_eq!(decide(false, false, false, today()), None);
	}

	#[test]
	fn moving_an_enabled_reminder_to_a_passed_time_does_not_fire_on_save() {
		// reminder already on, today not handled yet; the new time (00:00)
		// has passed whenever this runs
		let (db, _path, _dir) = temp_db();
		db.set_setting(setting::REMINDER_ENABLED, "true").unwrap();
		db.set_setting(setting::REMINDER_TIME, "23:59").unwrap();
		db.set_setting(setting::REMINDER_LAST_FIRED, "2000-01-01")
			.unwrap();
		persist_user_settings(&db, None, None, Some(&time_only("00:00"))).expect("save");
		assert_eq!(
			db.get_setting(setting::REMINDER_LAST_FIRED),
			Some(today()),
			"today is handled in the same save, so the woken scheduler waits"
		);
	}

	#[test]
	fn moving_an_enabled_reminder_to_a_later_time_today_still_fires_today() {
		let Some(later) = a_time_still_ahead() else {
			return;
		};
		// enabled after the default time: today was marked handled
		let (db, _path, _dir) = temp_db();
		db.set_setting(setting::REMINDER_TIME, "00:00").unwrap();
		persist_user_settings(
			&db,
			None,
			None,
			Some(&[json!({ "title": "Daily intention reminder", "enabled": true })]),
		)
		.expect("enable");
		assert_eq!(db.get_setting(setting::REMINDER_LAST_FIRED), Some(today()));
		// a second save picks a time that is still ahead
		persist_user_settings(&db, None, None, Some(&time_only(later))).expect("move");
		assert_eq!(
			db.get_setting(setting::REMINDER_LAST_FIRED).as_deref(),
			Some(""),
			"the handled mark is cleared, or the new time would be skipped today"
		);
	}

	#[test]
	fn enabling_from_the_tray_re_decides_a_mark_left_from_before() {
		let (db, _path, _dir) = temp_db();
		// time already past: handled, so the toggle fires nothing
		db.set_setting(setting::REMINDER_TIME, "00:00").unwrap();
		crate::reminders::record_enabled(&db).expect("enable");
		assert_eq!(db.get_setting(setting::REMINDER_LAST_FIRED), Some(today()));

		// switched off, moved to a time still ahead in Settings (which
		// leaves the mark of a disabled reminder alone), switched on again
		let Some(later) = a_time_still_ahead() else {
			return;
		};
		persist_user_settings(&db, None, None, Some(&time_only(later))).expect("move");
		assert_eq!(db.get_setting(setting::REMINDER_LAST_FIRED), Some(today()));
		crate::reminders::record_enabled(&db).expect("enable again");
		assert_eq!(
			db.get_setting(setting::REMINDER_LAST_FIRED).as_deref(),
			Some(""),
			"the stale mark is cleared, or today's reminder would be skipped"
		);
	}

	#[test]
	fn re_sending_the_same_time_leaves_todays_mark_alone() {
		// the form sends the time on every save: a reminder that already
		// fired today must not be re-armed by saving something else
		let (db, _path, _dir) = temp_db();
		db.set_setting(setting::REMINDER_ENABLED, "true").unwrap();
		db.set_setting(setting::REMINDER_TIME, "23:59").unwrap();
		db.set_setting(setting::REMINDER_LAST_FIRED, "fired-marker")
			.unwrap();
		persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada" })),
			None,
			Some(&reminder("23:59:00")),
		)
		.expect("save");
		assert_eq!(
			db.get_setting(setting::REMINDER_LAST_FIRED).as_deref(),
			Some("fired-marker")
		);
	}

	#[test]
	fn a_disabled_reminder_never_touches_the_mark() {
		let (db, _path, _dir) = temp_db();
		db.set_setting(setting::REMINDER_LAST_FIRED, "fired-marker")
			.unwrap();
		persist_user_settings(&db, None, None, Some(&time_only("00:00"))).expect("save");
		assert_eq!(
			db.get_setting(setting::REMINDER_LAST_FIRED).as_deref(),
			Some("fired-marker")
		);
	}

	#[test]
	fn a_valid_form_persists_every_field() {
		let (db, _path, _dir) = temp_db();
		let update = persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada", "timezone": "Europe/Berlin" })),
			Some(&[2, 99, 1, 2]),
			Some(&reminder("08:00")),
		)
		.expect("valid form");
		assert_eq!(update.reminder_enabled_after, Some(true));
		assert!(update.time_changed);
		assert_eq!(db.get_setting(setting::USER_NAME).as_deref(), Some("Ada"));
		assert_eq!(
			db.get_setting(setting::ENABLED_LOG_QUESTION_IDS).as_deref(),
			Some("[1,2]"),
			"unknown ids dropped, sorted, deduped"
		);
		assert_eq!(
			db.get_setting(setting::REMINDER_TIME).as_deref(),
			Some("08:00")
		);
	}

	#[test]
	fn an_invalid_timezone_rejects_the_whole_form() {
		let (db, _path, _dir) = temp_db();
		let err = persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada", "timezone": "Mars/Olympus_Mons" })),
			None,
			Some(&reminder("08:00")),
		)
		.expect_err("a non-empty timezone must parse as an IANA zone name");
		assert!(err.contains("invalid timezone"), "unexpected: {err}");
		for key in [
			setting::USER_NAME,
			setting::USER_TIMEZONE,
			setting::REMINDER_TIME,
		] {
			assert_eq!(
				db.get_setting(key),
				None,
				"{key} leaked from a rejected form"
			);
		}
	}

	#[test]
	fn an_empty_timezone_stays_allowed_as_the_os_local_fallback() {
		let (db, _path, _dir) = temp_db();
		persist_user_settings(
			&db,
			Some(&json!({ "name": "Ada", "timezone": "" })),
			None,
			None,
		)
		.expect("empty means 'follow the OS zone', not an error");
		assert_eq!(db.get_setting(setting::USER_NAME).as_deref(), Some("Ada"));
		assert_eq!(
			db.get_setting(setting::USER_TIMEZONE).as_deref(),
			Some(""),
			"the empty value persists (no OS-local zone is substituted here)"
		);
	}

	#[test]
	fn a_zone_save_switches_the_active_zone_without_restart() {
		let (db, _path, _dir) = temp_db();
		persist_user_settings(&db, Some(&json!({ "timezone": "Asia/Tokyo" })), None, None)
			.expect("save Tokyo");
		assert_eq!(
			db.active_zone()
				.and_then(|tz| tz.iana_name().map(ToOwned::to_owned)),
			Some("Asia/Tokyo".to_string()),
			"the zone takes effect on the open database, not after a restart"
		);
		persist_user_settings(
			&db,
			Some(&json!({ "timezone": "America/New_York" })),
			None,
			None,
		)
		.expect("switch zone");
		assert_eq!(
			db.active_zone()
				.and_then(|tz| tz.iana_name().map(ToOwned::to_owned)),
			Some("America/New_York".to_string()),
			"a later save replaces the earlier zone"
		);
	}

	#[test]
	fn a_timezone_only_save_re_arms_the_scheduler() {
		let zone_only =
			super::collect_user_settings(Some(&json!({ "timezone": "Asia/Tokyo" })), None, None)
				.expect("valid zone-only form");
		assert!(
			super::wakes_scheduler(&zone_only),
			"the due instant moves with the zone"
		);
		let nothing = super::collect_user_settings(Some(&json!({ "name": "Ada" })), None, None)
			.expect("name-only form");
		assert!(
			!super::wakes_scheduler(&nothing),
			"a name-only save must not wake the loop"
		);
	}
}
