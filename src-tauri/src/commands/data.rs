use tauri::Manager;

use crate::commands::{run_blocking, run_blocking_write};
use crate::db::{DEFAULT_LOG_QUESTIONS, SURVEY_QUESTIONS};
use crate::types::{DailyStatus, IdeaItem, IdeaType, LogAnswerItem, LogQuestionItem, UserData};
use crate::AppState;

fn idea_list(ideas: Vec<IdeaItem>) -> serde_json::Value {
	serde_json::json!({ "ideas": ideas })
}

/// Upper bounds on webview-supplied payloads: normal use is orders of
/// magnitude below these, so anything larger is a bug or a compromised
/// webview trying to exhaust memory or disk.
const MAX_RESULT_BYTES: usize = 2 * 1024 * 1024;
const MAX_TRANSCRIPT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STRUCTURED_BYTES: usize = 1024 * 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024;
const MAX_NOTE_BYTES: usize = 16 * 1024;
const MAX_SURVEY_BYTES: usize = 64 * 1024;
/// Longest idea title, in characters. Share files refuse a longer one on
/// import, so nothing longer is stored here either: an idea that can be
/// created must also be shareable.
pub(crate) const MAX_TITLE_CHARS: usize = 200;

/// `title` cut to [`MAX_TITLE_CHARS`] (for derived titles, where a long
/// heading is not an error).
pub(crate) fn cap_title(title: &str) -> String {
	title.chars().take(MAX_TITLE_CHARS).collect()
}

/// An explicitly given title (a rename) must fit: silently cutting what
/// the person typed would be worse than saying so.
fn ensure_title_fits(title: &str) -> Result<(), String> {
	let length = title.chars().count();
	if length > MAX_TITLE_CHARS {
		return Err(format!(
			"the title is too long ({length} characters, at most {MAX_TITLE_CHARS} accepted)"
		));
	}
	Ok(())
}

fn ensure_within(field: &str, value: &str, max: usize) -> Result<(), String> {
	if value.len() > max {
		return Err(format!(
			"{field} is too large ({} bytes, at most {max} accepted)",
			value.len()
		));
	}
	Ok(())
}

#[tauri::command]
pub async fn get_user(app: tauri::AppHandle) -> Result<UserData, String> {
	run_blocking("get user", move || {
		let state = app.state::<AppState>();
		let name = state
			.db
			.get_setting(crate::keys::setting::USER_NAME)
			.filter(|s| !s.is_empty());
		let timezone = state
			.db
			.get_setting(crate::keys::setting::USER_TIMEZONE)
			.filter(|s| !s.is_empty());
		let created_at = state
			.db
			.get_setting(crate::keys::setting::CREATED_AT)
			.unwrap_or_else(|| "1970-01-01T00:00:00".into());
		Ok(UserData {
			name,
			timezone,
			created_at,
		})
	})
	.await
}

#[tauri::command]
pub async fn get_daily_status(app: tauri::AppHandle) -> Result<DailyStatus, String> {
	run_blocking("daily status", move || {
		let state = app.state::<AppState>();
		state.db.get_daily_status()
	})
	.await
}

/// Open the app's data folder (database, models metadata) in the
/// system file manager. Async: the opener call blocks, and a sync
/// command would run it on the main (UI) thread.
#[tauri::command]
pub async fn open_data_folder(app: tauri::AppHandle) -> Result<(), String> {
	run_blocking("open data folder", move || {
		let dir = app.state::<AppState>().data_dir.clone();
		open_in_file_manager(&app, &dir)
	})
	.await
}

/// The newest brainstory log file in `dir` (rotation may have renamed
/// it): the `brainstory*` entry with the latest mtime, None when the
/// directory holds no log or cannot be read.
fn newest_log_file(dir: &std::path::Path) -> Option<std::path::PathBuf> {
	std::fs::read_dir(dir).ok().and_then(|entries| {
		entries
			.filter_map(|entry| entry.ok())
			.filter(|entry| {
				entry
					.file_name()
					.to_string_lossy()
					.starts_with("brainstory")
			})
			.max_by_key(|entry| {
				entry
					.metadata()
					.ok()
					.and_then(|meta| meta.modified().ok())
					.map(|time| {
						time.duration_since(std::time::UNIX_EPOCH)
							.map(|d| d.as_secs())
							.unwrap_or(0)
					})
					.unwrap_or(0)
			})
			.map(|entry| entry.path())
	})
}

/// Reveal the newest log file in the system file manager. Async: the
/// directory walk and the opener call both block.
#[tauri::command]
pub async fn open_log_folder(app: tauri::AppHandle) -> Result<(), String> {
	run_blocking("open log folder", move || {
		let dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
		match newest_log_file(&dir) {
			Some(file) => reveal_in_file_manager(&app, &file),
			None => open_in_file_manager(&app, &dir),
		}
	})
	.await
}

fn open_in_file_manager(app: &tauri::AppHandle, path: &std::path::Path) -> Result<(), String> {
	use tauri_plugin_opener::OpenerExt;
	app.opener()
		.open_path(path.to_string_lossy().to_string(), None::<&str>)
		.map_err(|e| e.to_string())
}

fn reveal_in_file_manager(app: &tauri::AppHandle, path: &std::path::Path) -> Result<(), String> {
	use tauri_plugin_opener::OpenerExt;
	app.opener()
		.reveal_item_in_dir(path.to_string_lossy().to_string())
		.map_err(|e| e.to_string())
}

/// A diagnostics bundle for support: app version, OS, the active engine
/// statuses, free disk space and the tail of the log. Nothing leaves the
/// device - the caller copies it to the clipboard. Async: reading the
/// log (up to 2 MB) and the free-space stat block.
#[tauri::command]
pub async fn copy_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
	run_blocking("copy diagnostics", move || {
		let state = app.state::<AppState>();
		let mut report = String::new();
		report.push_str(&format!(
			"Brainstory {} ({})\n",
			env!("CARGO_PKG_VERSION"),
			std::env::consts::OS
		));
		let llm = state.llm_status.lock().unwrap_or_else(|e| e.into_inner());
		report.push_str(&format!(
			"LLM: {:?} {}\n",
			llm.state,
			llm.model_id.as_deref().unwrap_or("-")
		));
		drop(llm);
		let stt = state.stt_status.lock().unwrap_or_else(|e| e.into_inner());
		report.push_str(&format!(
			"STT: {:?} {}\n",
			stt.state,
			stt.model_id.as_deref().unwrap_or("-")
		));
		drop(stt);
		if let Ok(free) = fs4::available_space(&state.data_dir) {
			report.push_str(&format!("free disk: {} MB\n", free / (1024 * 1024)));
		}
		if let Ok(dir) = app.path().app_log_dir() {
			if let Some(file) = newest_log_file(&dir) {
				if let Ok(contents) = std::fs::read_to_string(&file) {
					let tail: Vec<&str> = contents.lines().rev().take(50).collect();
					report.push_str("--- last log lines ---\n");
					for line in tail.iter().rev() {
						report.push_str(line);
						report.push('\n');
					}
				}
			}
		}
		Ok(report)
	})
	.await
}

/// Enumerate the machine's microphones: (name, is-default). Async:
/// cpal/CoreAudio device enumeration blocks (the same reason
/// start_voice_capture is async).
#[tauri::command]
pub async fn list_input_devices() -> Result<Vec<serde_json::Value>, String> {
	run_blocking("list input devices", move || {
		Ok(crate::voice::list_input_devices()
			.into_iter()
			.map(|(name, is_default)| serde_json::json!({ "name": name, "isDefault": is_default }))
			.collect())
	})
	.await
}

/// The stored microphone preference (empty = system default). Async:
/// the SQLite read sits behind a 5 s busy timeout.
#[tauri::command]
pub async fn get_input_device(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	run_blocking("get input device", move || {
		let state = app.state::<AppState>();
		Ok(serde_json::json!({
			"name": state.db.get_setting(crate::keys::setting::INPUT_DEVICE).unwrap_or_default(),
		}))
	})
	.await
}

/// Store the preferred microphone (empty name = system default). Takes
/// effect on the next recording.
#[tauri::command]
pub async fn set_input_device(app: tauri::AppHandle, name: Option<String>) -> Result<(), String> {
	let name = name.unwrap_or_default();
	let stored = name.clone();
	run_blocking_write(app, "set input device", move |state| {
		state
			.db
			.set_setting(crate::keys::setting::INPUT_DEVICE, &stored)
	})
	.await?;
	crate::voice::set_preferred_device(&name);
	Ok(())
}

/// Record ~2 s from the preferred microphone and report the peak level
/// (0..1), so the wrong device is visible before talking into it.
#[tauri::command]
pub async fn test_input_device() -> Result<serde_json::Value, String> {
	tauri::async_runtime::spawn_blocking(|| {
		// a live capture (an idea being recorded) must not be stopped and
		// its audio consumed by a two-second mic test
		if crate::voice::is_capturing() {
			return Err("a recording is in progress".into());
		}
		// The test owns its capture only within the page generation it
		// started under: a page load during the two seconds abandons the
		// test capture and bumps the generation, and whatever records
		// after that belongs to the new page.
		let generation = crate::voice::current_page_generation();
		crate::voice::start_capture_for(generation)?;
		std::thread::sleep(std::time::Duration::from_millis(2_000));
		if !mic_test_may_stop(generation, crate::voice::current_page_generation()) {
			return Err("the microphone test was interrupted".into());
		}
		let wav = crate::voice::stop_capture()?;
		let samples = crate::stt::wav_to_samples(&wav)?;
		let peak = samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
		// a healthy voice lands well above 0.05; digital silence is ~0
		Ok(serde_json::json!({ "peak": peak }))
	})
	.await
	.map_err(|e| e.to_string())?
}

/// Whether the microphone test may stop the current capture: only while
/// the page generation it started under is still the current one. After
/// a page load the test's own capture is already gone (abandoned), and
/// `stop_capture` - which reads the generation when it is called - would
/// take a recording the new page started in the meantime.
fn mic_test_may_stop(started_under: u64, current: u64) -> bool {
	started_under == current
}

/// Replace an idea's summary with a manually edited one. The structured
/// feedback document is cleared (it no longer matches the text).
#[tauri::command]
pub async fn set_idea_result(
	app: tauri::AppHandle,
	idea_id: String,
	result: String,
	expected_previous_result: Option<String>,
) -> Result<(), String> {
	let result = result.trim().to_string();
	if result.is_empty() {
		return Err("the summary cannot be empty".into());
	}
	run_blocking_write(app, "set idea result", move |state| {
		ensure_within("result", &result, MAX_RESULT_BYTES)?;
		state
			.db
			.set_idea_result_checked(&idea_id, &result, expected_previous_result.as_deref())
	})
	.await
}

/// Link an idea to a daily log that was submitted after the idea was
/// created (the daily-intent session's backfill path).
#[tauri::command]
pub async fn link_idea_log(
	app: tauri::AppHandle,
	idea_id: String,
	log_id: String,
) -> Result<(), String> {
	if log_id.trim().is_empty() {
		return Err("log id must not be empty".into());
	}
	run_blocking_write(app, "link idea log", move |state| {
		state.db.link_idea_log(&idea_id, &log_id)
	})
	.await
}

#[tauri::command]
pub async fn get_all_ideas(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	run_blocking("list ideas", move || {
		let state = app.state::<AppState>();
		Ok(idea_list(state.db.list_ideas()?))
	})
	.await
}

#[tauri::command]
pub async fn get_idea(app: tauri::AppHandle, idea_id: String) -> Result<IdeaItem, String> {
	run_blocking("get idea", move || {
		let state = app.state::<AppState>();
		match state.db.get_idea(&idea_id)? {
			Some(idea) => Ok(idea),
			None => Err(format!("idea {idea_id} not found")),
		}
	})
	.await
}

#[tauri::command]
pub async fn get_idea_children(
	app: tauri::AppHandle,
	idea_id: String,
) -> Result<serde_json::Value, String> {
	run_blocking("get idea children", move || {
		let state = app.state::<AppState>();
		Ok(idea_list(state.db.get_idea_children(&idea_id)?))
	})
	.await
}

#[tauri::command]
pub async fn create_idea(
	app: tauri::AppHandle,
	result: Option<String>,
	transcript: Option<Vec<crate::types::ChatMessage>>,
	parent_idea_id: Option<String>,
	idea_metadata: Option<serde_json::Value>,
	idea_type: Option<IdeaType>,
	log_id: Option<String>,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "create idea", move |state| {
		let id = uuid::Uuid::new_v4().to_string();
		let idea_type = idea_type.unwrap_or_default();
		let result = result.unwrap_or_default();
		let transcript = transcript.unwrap_or_default();
		ensure_within("result", &result, MAX_RESULT_BYTES)?;
		ensure_within(
			"transcript",
			&serde_json::to_string(&transcript).unwrap_or_default(),
			MAX_TRANSCRIPT_BYTES,
		)?;
		let metadata = idea_metadata.unwrap_or_else(|| serde_json::json!({}));
		ensure_within("ideaMetadata", &metadata.to_string(), MAX_METADATA_BYTES)?;

		// (The parent's existence is verified inside insert_idea's
		// transaction, so a concurrent delete can't create an orphan.)

		store_new_idea(
			&state.db,
			NewIdeaFields {
				id: &id,
				idea_type,
				result: &result,
				transcript: &transcript,
				metadata: &metadata,
				parent_idea_id: parent_idea_id.as_deref(),
				log_id: log_id.as_deref(),
			},
		)?;

		Ok(serde_json::json!({ "id": id }))
	})
	.await
}

/// What `create_idea` stores, after its size checks.
struct NewIdeaFields<'a> {
	id: &'a str,
	idea_type: IdeaType,
	result: &'a str,
	transcript: &'a [crate::types::ChatMessage],
	metadata: &'a serde_json::Value,
	parent_idea_id: Option<&'a str>,
	log_id: Option<&'a str>,
}

/// Derive the title and insert the idea. A daily intent goes through its
/// own insert (idea + daily row in one transaction) and carries the log
/// it was started from like every other idea: the log normally exists
/// first, so this insert is where that link is written.
fn store_new_idea(db: &crate::db::Db, idea: NewIdeaFields<'_>) -> Result<(), String> {
	let title = if !idea.result.is_empty() {
		title_from_result(idea.result)
	} else {
		draft_title(idea.transcript)
	};
	if idea.idea_type == IdeaType::DailyIntent {
		db.create_daily_intent_idea_for_log(
			idea.id,
			&title,
			idea.result,
			idea.transcript,
			idea.metadata,
			idea.log_id,
		)
	} else {
		db.insert_idea(crate::db::NewIdea {
			id: idea.id,
			title: &title,
			idea_type: idea.idea_type,
			result: idea.result,
			structured_result: None,
			transcript: idea.transcript,
			metadata: idea.metadata,
			parent_idea_id: idea.parent_idea_id,
			log_id: idea.log_id,
			..Default::default()
		})
	}
}

#[tauri::command]
pub async fn update_idea(
	app: tauri::AppHandle,
	id: String,
	title: Option<String>,
	result: Option<String>,
	transcript: Option<Vec<crate::types::ChatMessage>>,
	structured_result: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "update idea", move |state| {
		if let Some(t) = &title {
			ensure_title_fits(t)?;
		}
		if let Some(r) = &result {
			ensure_within("result", r, MAX_RESULT_BYTES)?;
		}
		if let Some(t) = &transcript {
			ensure_within(
				"transcript",
				&serde_json::to_string(t).unwrap_or_default(),
				MAX_TRANSCRIPT_BYTES,
			)?;
		}
		if let Some(s) = &structured_result {
			ensure_within("structuredResult", &s.to_string(), MAX_STRUCTURED_BYTES)?;
		}
		// One lightweight read for the derived title, instead of parsing
		// the whole transcript; not-found is enforced inside the update
		// transaction (a concurrent delete can no longer slip past the
		// check).
		let existing = state.db.get_idea_title(&id)?;
		let derived_title = title_for_update(title, result.as_deref(), existing);
		// The daily-intent completion (when a nonempty result finishes an
		// idea that is today's intent) rides the same transaction inside
		// update_idea, so a failure there can't leave the result saved
		// with the day still incomplete.
		state.db.update_idea(
			&id,
			derived_title.as_deref(),
			result.as_deref(),
			transcript.as_deref(),
			structured_result.as_ref(),
		)?;
		Ok(serde_json::json!({ "id": id }))
	})
	.await
}

#[tauri::command]
pub async fn mark_idea_read(
	app: tauri::AppHandle,
	idea_id: String,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "mark idea read", move |state| {
		state.db.mark_idea_read(&idea_id)?;
		Ok(serde_json::json!({ "id": idea_id }))
	})
	.await
}

#[tauri::command]
pub async fn delete_idea(
	app: tauri::AppHandle,
	idea_id: String,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "delete idea", move |state| {
		let deleted = state.db.delete_idea(&idea_id)?;
		Ok(serde_json::json!({ "id": idea_id, "deleted": deleted }))
	})
	.await
}

/// Add a user note to an idea's writeup. Notes live in the same markdown
/// result as the writeup (under a "## Notes" section) and, structured,
/// in the idea's metadata - so the Summary tab and exports include them
/// while the note list stays editable.
#[tauri::command]
pub async fn add_idea_note(
	app: tauri::AppHandle,
	idea_id: String,
	note: String,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "add idea note", move |state| {
		let trimmed = note.trim();
		if trimmed.is_empty() {
			return Err("the note is empty".into());
		}
		ensure_within("note", trimmed, MAX_NOTE_BYTES)?;
		state.db.add_idea_note(&idea_id, trimmed)?;
		Ok(serde_json::json!({ "id": idea_id }))
	})
	.await
}

/// Replace one note's text (the note list's Edit action).
#[tauri::command]
pub async fn update_idea_note(
	app: tauri::AppHandle,
	idea_id: String,
	note_id: String,
	note: String,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "update idea note", move |state| {
		let trimmed = note.trim();
		if trimmed.is_empty() {
			return Err("the note is empty".into());
		}
		ensure_within("note", trimmed, MAX_NOTE_BYTES)?;
		state.db.update_idea_note(&idea_id, &note_id, trimmed)?;
		Ok(serde_json::json!({ "id": idea_id, "noteId": note_id }))
	})
	.await
}

/// Delete one note (the note list's Remove action).
#[tauri::command]
pub async fn delete_idea_note(
	app: tauri::AppHandle,
	idea_id: String,
	note_id: String,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "delete idea note", move |state| {
		state.db.delete_idea_note(&idea_id, &note_id)?;
		Ok(serde_json::json!({ "id": idea_id, "noteId": note_id }))
	})
	.await
}

#[tauri::command]
pub async fn get_log_questions(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	run_blocking("get log questions", move || {
		let state = app.state::<AppState>();
		let enabled_ids = enabled_log_ids(&state);
		let answers = state.db.get_log_answers_today()?;
		let log: Vec<LogQuestionItem> = DEFAULT_LOG_QUESTIONS
			.iter()
			.map(|(id, text, label)| LogQuestionItem {
				id: *id,
				text: text.to_string(),
				label: label.to_string(),
				value: answers
					.as_ref()
					.and_then(|a| a.iter().find(|item| item.id == *id).map(|item| item.value)),
			})
			.filter(|q| enabled_ids.contains(&q.id))
			.collect();
		Ok(serde_json::json!({ "log": log }))
	})
	.await
}

#[tauri::command]
pub async fn submit_log(
	app: tauri::AppHandle,
	log: Vec<LogAnswerItem>,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "submit log", move |state| {
		ensure_within(
			"log",
			&serde_json::to_string(&log).unwrap_or_default(),
			MAX_METADATA_BYTES,
		)?;
		let id = uuid::Uuid::new_v4().to_string();
		state.db.insert_log(&id, &log)?;
		Ok(serde_json::json!({ "id": id }))
	})
	.await
}

/// Not called by the desktop UI (kept from the web-app API surface for
/// future parity; the reflection survey flow has no UI here yet).
#[tauri::command]
pub fn get_survey_fields() -> serde_json::Value {
	serde_json::json!({ "ids": SURVEY_QUESTIONS, "range": 5 })
}

#[tauri::command]
pub async fn submit_survey(
	app: tauri::AppHandle,
	survey: serde_json::Value,
	idea_id: Option<String>,
) -> Result<serde_json::Value, String> {
	run_blocking_write(app, "submit survey", move |state| {
		ensure_within("survey", &survey.to_string(), MAX_SURVEY_BYTES)?;
		let id = uuid::Uuid::new_v4().to_string();
		state.db.insert_survey(&id, idea_id.as_deref(), &survey)?;
		Ok(serde_json::json!({ "id": id }))
	})
	.await
}

#[tauri::command]
pub fn get_notifications() -> serde_json::Value {
	// Sharing (and therefore share notifications) is removed in the desktop app.
	serde_json::json!({ "notifications": [] })
}

pub fn enabled_log_ids(state: &AppState) -> Vec<i64> {
	state
		.db
		.get_setting(crate::keys::setting::ENABLED_LOG_QUESTION_IDS)
		.and_then(|s| serde_json::from_str::<Vec<i64>>(&s).ok())
		.map(|ids| {
			// ignore ids that don't correspond to a known question
			ids.into_iter()
				.filter(|id| DEFAULT_LOG_QUESTIONS.iter().any(|(qid, _, _)| qid == id))
				.collect::<Vec<_>>()
		})
		.filter(|ids| !ids.is_empty())
		.unwrap_or_else(|| DEFAULT_LOG_QUESTIONS.iter().map(|(id, _, _)| *id).collect())
}

/// The title an update_idea call saves: an explicit title wins. The
/// first nonempty result (the finish) replaces the provisional draft
/// title (the opening answer) with the document's heading; once the idea
/// is finished, its title (possibly renamed by the user) stays unless it
/// is empty. `existing` is (title, has_result), None for a missing row.
fn title_for_update(
	title: Option<String>,
	result: Option<&str>,
	existing: Option<(String, bool)>,
) -> Option<String> {
	if title.is_some() {
		return title;
	}
	let result = result.filter(|r| !r.is_empty())?;
	let (existing_title, finished) = existing.unwrap_or_default();
	(!finished || existing_title.trim().is_empty()).then(|| title_from_result(result))
}

/// Provisional title of an unfinished idea: its first real answer.
fn draft_title(transcript: &[crate::types::ChatMessage]) -> String {
	transcript
		.iter()
		.find(|message| {
			let content = message.content.trim();
			message.role == "user"
				&& !content.is_empty()
				&& content != crate::types::ASK_A_DIFFERENT_QUESTION
		})
		.map(|message| {
			message
				.content
				.split_whitespace()
				.collect::<Vec<_>>()
				.join(" ")
				.chars()
				.take(60)
				.collect()
		})
		.unwrap_or_default()
}

/// The title of a finished document: its first section heading (the same
/// headings the idea page splits on, so never a `# comment` inside a
/// code block), else its first line.
fn title_from_result(result: &str) -> String {
	let heading = crate::db::sections::doc_lines(result)
		.filter_map(|line| line.heading)
		.map(|heading| heading.trim_start_matches('#').trim())
		.find(|title| !title.is_empty());
	if let Some(title) = heading {
		// a heading can be a whole paragraph; a title cannot
		return cap_title(title);
	}
	result
		.lines()
		.next()
		.unwrap_or("")
		.trim()
		// a deeper heading ("### Notes") is not a section, but its
		// markers are no part of a title either
		.trim_start_matches('#')
		.trim()
		.chars()
		.take(60)
		.collect()
}

#[cfg(test)]
mod tests {
	use super::{
		draft_title, enabled_log_ids, ensure_title_fits, ensure_within, mic_test_may_stop,
		store_new_idea, title_for_update, title_from_result, NewIdeaFields, MAX_TITLE_CHARS,
	};
	use crate::types::IdeaType;
	use crate::AppState;

	fn state() -> (AppState, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("make models dir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		(AppState::new(db, dir.path().to_path_buf()), dir)
	}

	#[test]
	fn enabled_log_ids_filters_unknown_and_falls_back_to_all() {
		let (state, _dir) = state();
		// no setting yet: every default question is enabled
		assert_eq!(
			enabled_log_ids(&state),
			crate::db::DEFAULT_LOG_QUESTIONS
				.iter()
				.map(|(id, _, _)| *id)
				.collect::<Vec<_>>()
		);
		// garbage / unknown ids are dropped, real ones kept in stored order
		state
			.db
			.set_setting(crate::keys::setting::ENABLED_LOG_QUESTION_IDS, "[2, 99, 1]")
			.expect("set");
		assert_eq!(enabled_log_ids(&state), vec![2, 1]);
		// an empty (or all-unknown) selection falls back to all rather
		// than disabling the daily log entirely
		state
			.db
			.set_setting(crate::keys::setting::ENABLED_LOG_QUESTION_IDS, "[99]")
			.expect("set");
		assert_eq!(
			enabled_log_ids(&state),
			crate::db::DEFAULT_LOG_QUESTIONS
				.iter()
				.map(|(id, _, _)| *id)
				.collect::<Vec<_>>()
		);
	}

	#[test]
	fn draft_title_uses_first_meaningful_answer() {
		let message = |role: &str, content: &str| crate::types::ChatMessage {
			role: role.into(),
			content: content.into(),
		};
		assert_eq!(
			draft_title(&[
				message("assistant", "Question"),
				message("user", crate::types::ASK_A_DIFFERENT_QUESTION),
				message("user", "  A   useful\nidea  ")
			]),
			"A useful idea"
		);
		assert_eq!(
			draft_title(&[message("user", &"x".repeat(80))])
				.chars()
				.count(),
			60
		);
	}

	#[test]
	fn finishing_replaces_the_draft_title_but_keeps_a_finished_one() {
		let doc = Some("# Garden Plan\n\nbody");
		let draft = || Some(("um so I was thinking about my garden".to_string(), false));
		// the finish: draft title -> document heading
		assert_eq!(
			title_for_update(None, doc, draft()).as_deref(),
			Some("Garden Plan")
		);
		// transcript-only autosave: untouched
		assert_eq!(title_for_update(None, None, draft()), None);
		assert_eq!(title_for_update(None, Some(""), draft()), None);
		// an explicit title always wins
		assert_eq!(
			title_for_update(Some("Mine".into()), doc, draft()).as_deref(),
			Some("Mine")
		);
		// already finished (maybe renamed): kept, unless empty
		assert_eq!(
			title_for_update(None, doc, Some(("Renamed".into(), true))),
			None
		);
		assert_eq!(
			title_for_update(None, doc, Some((" ".into(), true))).as_deref(),
			Some("Garden Plan")
		);
	}

	#[test]
	fn title_from_result_prefers_heading_then_first_line_60_chars() {
		assert_eq!(
			title_from_result("## The Heading\n\nbody"),
			"The Heading",
			"first heading wins"
		);
		assert_eq!(title_from_result("no heading\nsecond line"), "no heading");
		assert_eq!(title_from_result("### Deep\n\nbody"), "Deep");
		assert_eq!(
			title_from_result("```sh\n# install deps\n```\n\n## Setup\n"),
			"Setup",
			"a comment in a code block is not a heading"
		);
		let sixty_a = "a".repeat(80);
		let title = title_from_result(&sixty_a);
		assert_eq!(title.chars().count(), 60, "first line capped at 60 chars");
		assert!(title.starts_with('a'));
	}

	#[test]
	fn titles_never_exceed_what_a_share_file_may_carry() {
		// a heading that is a whole paragraph is cut, not stored whole
		let long_heading = format!("# {}\n\nbody", "h".repeat(500));
		assert_eq!(
			title_from_result(&long_heading).chars().count(),
			MAX_TITLE_CHARS
		);
		// multi-byte characters are counted as characters
		let wide = format!("# {}", "\u{00e9}".repeat(300));
		assert_eq!(title_from_result(&wide).chars().count(), MAX_TITLE_CHARS);
		// the finish path derives its title the same way
		assert_eq!(
			title_for_update(None, Some(&long_heading), None)
				.expect("derived")
				.chars()
				.count(),
			MAX_TITLE_CHARS
		);
		// an explicit rename is refused, with the limit named
		assert!(ensure_title_fits(&"t".repeat(MAX_TITLE_CHARS)).is_ok());
		let err = ensure_title_fits(&"t".repeat(MAX_TITLE_CHARS + 1)).expect_err("too long");
		assert!(err.contains("201 characters"), "{err}");
		assert!(err.contains("200"), "{err}");
	}

	#[test]
	fn a_daily_intent_started_after_its_log_keeps_the_log_link() {
		// the normal order: the log is filled in first, then the session
		let (state, _dir) = state();
		let metadata = serde_json::json!({});
		let idea = |id: &'static str, idea_type| NewIdeaFields {
			id,
			idea_type,
			result: "",
			transcript: &[],
			metadata: &metadata,
			parent_idea_id: None,
			log_id: Some("log-1"),
		};
		store_new_idea(&state.db, idea("intent", IdeaType::DailyIntent)).expect("intent");
		store_new_idea(&state.db, idea("plain", IdeaType::Original)).expect("original");
		// nothing reads the column through the API yet: check the row
		let conn = rusqlite::Connection::open(_dir.path().join("t.db")).expect("open");
		for id in ["intent", "plain"] {
			let log_id: Option<String> = conn
				.query_row("SELECT log_id FROM ideas WHERE id = ?1", [id], |row| {
					row.get(0)
				})
				.expect("row");
			assert_eq!(log_id.as_deref(), Some("log-1"), "{id} lost its log link");
		}
		// and it is today's intent, as before
		assert_eq!(
			state.db.get_daily_status().expect("status").intent_idea_id,
			Some("intent".to_string())
		);
	}

	#[test]
	fn the_mic_test_only_stops_a_capture_of_its_own_page_generation() {
		assert!(mic_test_may_stop(7, 7));
		// a page load in between abandoned the test capture: whatever is
		// recording now is the new page's
		assert!(!mic_test_may_stop(7, 8));
	}

	#[test]
	fn oversized_payloads_are_rejected_with_the_field_named() {
		assert!(ensure_within("note", "short", 16).is_ok());
		let err = ensure_within("note", &"x".repeat(17), 16).expect_err("over the limit");
		assert!(err.contains("note"), "{err}");
		assert!(err.contains("17 bytes"), "{err}");
	}
}
