use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tauri::{AppHandle, Manager, State};

use crate::db::sections::doc_lines;
use crate::llm::{ExternalLlm, GenerationOutcome, GenerationResult, StopReason};
use crate::models::{AiSettings, AppState};
use crate::prompts::{ChatType, PromptRequest};
use crate::stt;
use crate::types::{ChatMessage, StreamEvent};

/// Cancel any in-flight generation and return the fresh token for this one.
/// The whole swap happens under one lock so two overlapping generations can
/// never end up with a token that `cancel_generation` can't reach.
fn take_cancel_token(state: &AppState) -> Arc<AtomicBool> {
	let token = Arc::new(AtomicBool::new(false));
	let mut current = state
		.generation_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let old = std::mem::replace(&mut *current, token.clone());
	old.store(true, Ordering::Relaxed);
	token
}

/// Cancel any in-flight transcription and return the fresh token for this
/// one (the same swap discipline as `take_cancel_token`).
fn take_transcription_token(state: &AppState) -> Arc<AtomicBool> {
	let token = Arc::new(AtomicBool::new(false));
	let mut current = state
		.transcription_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let old = std::mem::replace(&mut *current, token.clone());
	old.store(true, Ordering::Relaxed);
	token
}

/// Install a fresh transcription token WITHOUT cancelling the previous
/// one yet, for a call that may still turn out to have nothing to
/// transcribe (a stop with no recording). From here on
/// `cancel_transcription` reaches the new token. Returns (new, previous):
/// the caller either supersedes the previous transcription
/// (`previous.store(true)`) or hands the slot back with
/// [`restore_transcription_token`].
fn install_transcription_token(state: &AppState) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
	let token = Arc::new(AtomicBool::new(false));
	let mut current = state
		.transcription_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let previous = std::mem::replace(&mut *current, token.clone());
	(token, previous)
}

/// Undo [`install_transcription_token`]: put `previous` back unless a
/// newer call has taken the slot since. A cancel that arrived on `ours`
/// in the meantime was the user cancelling whatever was transcribing,
/// so it is passed on.
fn restore_transcription_token(
	state: &AppState,
	ours: &Arc<AtomicBool>,
	previous: Arc<AtomicBool>,
) {
	if ours.load(Ordering::Relaxed) {
		previous.store(true, Ordering::Relaxed);
	}
	let mut current = state
		.transcription_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	if Arc::ptr_eq(&current, ours) {
		*current = previous;
	}
}

/// The context window a request should budget against: the external
/// endpoint's own limit when routed there, else the local window - the
/// one the resident engine was actually built for (the requested
/// setting clamped to the model's trained context), or, while no engine
/// is resident yet, the requested setting itself.
fn context_budget_tokens(state: &AppState, settings: &AiSettings) -> u32 {
	if settings.uses_external_llm() {
		return settings.ext_llm_ctx();
	}
	let loaded = state
		.runtime
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.llm
		.as_ref()
		.map(|engine| engine.built_ctx());
	local_ctx_budget(settings.llm_ctx_tokens, loaded)
}

/// The local window: what the loaded engine was built for when one is
/// resident, else the requested setting (0 = the app default). Pure,
/// for tests.
fn local_ctx_budget(requested: u32, loaded: Option<u32>) -> u32 {
	loaded.unwrap_or(if requested == 0 {
		crate::llm::DEFAULT_N_CTX
	} else {
		requested
	})
}

/// Whether the model carries the long interview prompt: the E4B-class
/// local model or an external endpoint (both handle a large system
/// prompt without crowding the conversation).
fn model_is_large(settings: &AiSettings) -> bool {
	settings.uses_external_llm() || settings.llm_model.contains("E4B")
}

/// The AI settings for one generation, read once on the blocking pool
/// (keychain + DB when the settings cache is cold), the way
/// transcribe_wav already reads them.
async fn read_ai_settings(app: &AppHandle) -> Result<AiSettings, String> {
	let app = app.clone();
	tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().ai_settings())
		.await
		.map_err(|e| format!("read ai settings task failed: {e}"))
}

/// RAII counter for a whole generation command, from before its first
/// await until its answer: the quick-capture shortcut must not navigate
/// away from one, even while it still waits for the model to load (when
/// it holds no [`GenerationGuard`]).
struct PendingGeneration<'a>(&'a AppState);

impl Drop for PendingGeneration<'_> {
	fn drop(&mut self) {
		self.0.pending_generations.fetch_sub(1, Ordering::SeqCst);
	}
}

/// Start a generation command: its cancel token (see
/// [`take_cancel_token`]) and the guard to hold until it answers.
fn begin_generation(state: &AppState) -> (Arc<AtomicBool>, PendingGeneration<'_>) {
	state.pending_generations.fetch_add(1, Ordering::SeqCst);
	(take_cancel_token(state), PendingGeneration(state))
}

/// RAII counter for in-flight generations: a model switch waits for
/// these to drain instead of yanking the engine's memory out from under
/// a live generation.
struct GenerationGuard<'a>(&'a AppState);

impl Drop for GenerationGuard<'_> {
	fn drop(&mut self) {
		// before the count drops: the idle unload checks both
		self.0.touch_llm();
		self.0.active_generations.fetch_sub(1, Ordering::SeqCst);
	}
}

fn enter_generation(state: &AppState) -> GenerationGuard<'_> {
	state.active_generations.fetch_add(1, Ordering::SeqCst);
	GenerationGuard(state)
}

/// Cancel an in-flight transcription. The token is checked before the
/// request and every 150 ms while it is in flight. The local whisper (and
/// Apple Speech) inference itself cannot be interrupted: a cancelled one
/// keeps running to completion in the background and its result is
/// discarded.
#[tauri::command]
pub fn cancel_transcription(app: AppHandle) {
	cancel_transcription_token(&app.state::<AppState>());
}

fn cancel_transcription_token(state: &AppState) {
	let token = state
		.transcription_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	token.store(true, Ordering::Relaxed);
}

#[tauri::command]
pub async fn transcribe(
	app: AppHandle,
	request: tauri::ipc::Request<'_>,
) -> Result<serde_json::Value, String> {
	let bytes: Vec<u8> = match request.body() {
		tauri::ipc::InvokeBody::Raw(raw) => raw.to_vec(),
		_ => return Err("expected raw audio bytes".into()),
	};
	// this call's cancel token, installed before any await so a cancel
	// can never land on the previous transcription's token instead
	let cancel = take_transcription_token(&app.state::<AppState>());
	transcribe_wav(app, bytes, cancel).await
}

/// The last microphone capture whose transcription has not succeeded
/// yet. `stop_and_transcribe` takes the only copy of the recording out
/// of the capture slot, so a failed transcription (endpoint down, model
/// still loading) would otherwise lose minutes of speech; it stays here
/// until it is transcribed, cancelled, discarded or superseded by a new
/// recording, and `retry_last_transcription` runs it again.
static RETAINED_CAPTURE: std::sync::Mutex<Option<Arc<Vec<u8>>>> = std::sync::Mutex::new(None);

fn retain_capture(wav: Vec<u8>) -> Arc<Vec<u8>> {
	let wav = Arc::new(wav);
	*RETAINED_CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = Some(wav.clone());
	wav
}

fn retained_capture() -> Option<Arc<Vec<u8>>> {
	RETAINED_CAPTURE
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone()
}

fn discard_retained_capture() {
	*RETAINED_CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Drop `wav` from the slot, unless a newer recording has replaced it
/// (a cancelled local transcription can settle long after the user has
/// recorded again).
fn release_retained_capture(wav: &Arc<Vec<u8>>) {
	let mut slot = RETAINED_CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
	if slot.as_ref().is_some_and(|kept| Arc::ptr_eq(kept, wav)) {
		*slot = None;
	}
}

/// Whether a transcription outcome leaves the recording worth keeping:
/// only a real failure does. A success has delivered it, and a cancel
/// is the user discarding it.
fn capture_survives(outcome: &Result<serde_json::Value, String>) -> bool {
	matches!(outcome, Err(e) if e != stt::TRANSCRIPTION_CANCELLED)
}

/// Transcribe a capture that is retained for a retry until it succeeds
/// or is cancelled.
async fn transcribe_retained(
	app: AppHandle,
	wav: Arc<Vec<u8>>,
	cancel: Arc<AtomicBool>,
) -> Result<serde_json::Value, String> {
	let outcome = transcribe_wav(app, wav.to_vec(), cancel).await;
	if !capture_survives(&outcome) {
		release_retained_capture(&wav);
	}
	outcome
}

/// Whether an external speech-to-text failure is worth one automatic
/// retry: the request never completed (connection dropped, timeout) or
/// the server answered with a retryable status. Anything else (bad key,
/// bad request, malformed answer) would only fail the same way again.
fn is_transient_stt_error(error: &str) -> bool {
	if error.starts_with(crate::stt::EXTERNAL_REQUEST_FAILED) {
		return true;
	}
	error
		.strip_prefix("external STT error (")
		.and_then(|rest| rest.get(..3))
		.and_then(|code| code.parse::<u16>().ok())
		.is_some_and(|code| code >= 500 || code == 408 || code == 429)
}

/// How long the single automatic external-STT retry waits first.
const STT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// The whole transcription path (validation, settings, engine wait,
/// silence gate, whisper run) over WAV bytes; shared by the transcribe
/// command (bytes from the webview) and stop_and_transcribe (bytes
/// that never left the process).
/// `cancel` is this call's token, installed by the command before its
/// first await (see `take_transcription_token`).
async fn transcribe_wav(
	app: AppHandle,
	bytes: Vec<u8>,
	cancel: Arc<AtomicBool>,
) -> Result<serde_json::Value, String> {
	if bytes.is_empty() {
		return Err("no audio received".into());
	}
	// 300 s of 16 kHz mono 16-bit WAV is ~9.6 MB and the recorder stops at
	// 4 minutes; anything larger is a bug or abuse. The decoder
	// materializes several times the input size, so refuse instead of
	// risking an OOM.
	const MAX_TRANSCRIBE_BYTES: usize = 32 * 1024 * 1024;
	if bytes.len() > MAX_TRANSCRIBE_BYTES {
		return Err(format!(
			"audio capture too large ({} MB, limit 32 MB)",
			bytes.len() / (1024 * 1024)
		));
	}

	// keychain/DB reads are blocking: keep them off the async workers
	let settings = {
		let app = app.clone();
		tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().ai_settings())
			.await
			.map_err(|e| format!("read ai settings task failed: {e}"))?
	};
	// a cancel during the settings read (or the capture conversion before
	// this call) already landed on this call's token
	if cancel.load(Ordering::Relaxed) {
		return Err(stt::TRANSCRIPTION_CANCELLED.into());
	}
	// Background-noise suppression, when switched on, cleans the audio
	// once here so every engine below (external, Apple, local) hears the
	// same denoised recording.
	let bytes = if settings.noise_reduction {
		tauri::async_runtime::spawn_blocking(move || crate::denoise::denoise_wav(&bytes))
			.await
			.map_err(|e| format!("noise reduction task failed: {e}"))??
	} else {
		bytes
	};
	if cancel.load(Ordering::Relaxed) {
		return Err(stt::TRANSCRIPTION_CANCELLED.into());
	}
	// STT offload rule: the external endpoint when switched on (sttMode);
	// otherwise the engine setting picks Apple Speech or local whisper.
	if settings.uses_external_stt() {
		let attempt = |wav: Vec<u8>| {
			stt::transcribe_external(
				&settings.ext_stt_base_url,
				&settings.ext_stt_api_key,
				&settings.ext_stt_model,
				wav,
				&cancel,
			)
		};
		let transcript = match attempt(bytes.clone()).await {
			// one automatic retry for a transient failure (a dropped
			// connection, a 5xx): the user should not have to notice it
			Err(e) if is_transient_stt_error(&e) => {
				log::warn!("external transcription failed ({e}); retrying once");
				tokio::time::sleep(STT_RETRY_DELAY).await;
				if cancel.load(Ordering::Relaxed) {
					return Err(stt::TRANSCRIPTION_CANCELLED.into());
				}
				attempt(bytes).await?
			}
			other => other?,
		};
		return Ok(serde_json::json!({ "transcript": transcript }));
	}

	// Apple Speech: tried whenever auto/apple is set AND the engine
	// exists on this system (no pointless clone + bridge call otherwise).
	// Auto falls back to whisper on any failure; an explicit Apple choice
	// on a supported system surfaces real failures (permission prompts,
	// asset problems) instead of hiding them behind whisper.
	if crate::apple::speech_available()
		&& matches!(
			settings.stt_engine,
			crate::models::SpeechEngine::Apple | crate::models::SpeechEngine::Auto
		) {
		if cancel.load(Ordering::Relaxed) {
			return Err(stt::TRANSCRIPTION_CANCELLED.into());
		}
		let apple_bytes = bytes.clone();
		let locale = settings.stt_language.clone();
		let result = tauri::async_runtime::spawn_blocking(move || {
			crate::stt_apple::transcribe(&apple_bytes, &locale)
		})
		.await
		.map_err(|e| e.to_string());
		// a cancel while Apple was transcribing must not fall through to
		// whisper (nor report a success)
		if cancel.load(Ordering::Relaxed) {
			return Err(stt::TRANSCRIPTION_CANCELLED.into());
		}
		match result {
			Ok(Ok(transcript)) => return Ok(serde_json::json!({ "transcript": transcript })),
			Ok(Err(e)) => {
				let explicit_supported = settings.stt_engine == crate::models::SpeechEngine::Apple
					&& crate::apple::speech_available();
				if explicit_supported {
					return Err(e);
				}
				log::warn!("Apple Speech unavailable ({e}); falling back to whisper");
			}
			Err(e) => log::warn!("Apple Speech task failed: {e}; falling back to whisper"),
		}
	}

	// the whisper slot may still be filling (startup load or a model
	// switch): wait instead of reporting "not downloaded"
	let engine = await_stt_engine(app.state::<AppState>().inner(), &cancel).await?;
	if cancel.load(Ordering::Relaxed) {
		return Err(stt::TRANSCRIPTION_CANCELLED.into());
	}

	// WAV decoding of a multi-minute recording is CPU work too; keep it off
	// the async runtime alongside the whisper inference. The configured
	// language rides along so multilingual models honor it.
	let language = settings.stt_language.clone();
	let cancel_for_task = std::sync::Arc::clone(&cancel);
	let models_dir = app.state::<AppState>().models_dir();
	let outcome = tauri::async_runtime::spawn_blocking(move || {
		let samples = stt::wav_to_samples(&bytes)?;
		// near-digital-silence (muted mic, bumped cable): whisper would
		// only hallucinate over it; report nothing was heard
		if stt::is_silent(&samples) {
			return Ok(String::new());
		}
		// the model hears only the speech: the pauses and room noise
		// whisper would hallucinate over are cut out, and Parakeet's
		// chunks are cut at pauses (see crate::vad)
		let ranges = match crate::vad::speech_ranges(&models_dir, &samples) {
			Ok(ranges) if ranges.is_empty() => return Ok(String::new()),
			Ok(ranges) => Some(ranges),
			Err(e) => {
				log::warn!("{e}; transcribing the whole recording");
				None
			}
		};
		// the cancel token rides into whisper: a cancelled run aborts
		// its inference instead of running beside the re-record
		engine.transcribe_speech(&samples, ranges.as_deref(), &language, &cancel_for_task)
	})
	.await
	.map_err(|e| e.to_string());
	// whisper cannot be interrupted mid-inference: a cancel discards the
	// outcome (the background call finishes on its own) and reports the
	// same cancellation the UI already knows
	if cancel.load(Ordering::Relaxed) {
		return Err(stt::TRANSCRIPTION_CANCELLED.into());
	}
	let transcript = outcome??;

	Ok(serde_json::json!({ "transcript": transcript }))
}

/// The fields every generation command shares, resolved from the same
/// positional Tauri args, plus the per-command streaming plumbing.
/// Which stream event the sink is being asked to emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitKind {
	Status,
	Chunk,
	Cumulative,
}

impl EmitKind {
	fn as_str(self) -> &'static str {
		match self {
			EmitKind::Status => "status",
			EmitKind::Chunk => "chunk",
			EmitKind::Cumulative => "cumulative",
		}
	}
}

#[derive(Debug, Clone)]
struct GenerateParams {
	messages: Vec<ChatMessage>,
	summarize: bool,
	chat_type: Option<String>,
	react_to: Option<String>,
	react_to_author: Option<String>,
	react_to_is_current_user: bool,
	structured_feedback: bool,
}

/// Largest accepted conversation (serialized): generous for hours of
/// talk, small enough that a buggy or hostile caller cannot balloon
/// the tokenizer.
const MAX_MESSAGES_BYTES: usize = 4 * 1024 * 1024;

/// Validate an IPC-submitted conversation: every role must be a real
/// chat role and the serialized size within bounds.
fn validate_messages(messages: &[ChatMessage]) -> Result<(), String> {
	for message in messages {
		if message.role != "user" && message.role != "assistant" {
			return Err(format!(
				"invalid message role {:?} (expected user or assistant)",
				message.role
			));
		}
	}
	let serialized = serde_json::to_string(messages).unwrap_or_default();
	if serialized.len() > MAX_MESSAGES_BYTES {
		return Err(format!(
			"conversation too large ({} MB, limit 4 MB)",
			serialized.len() / (1024 * 1024)
		));
	}
	Ok(())
}

impl GenerateParams {
	/// Resolve the prompt request; a react_to payload implies the
	/// feedback flow even if the frontend didn't label the chat type.
	fn into_request(self) -> PromptRequest {
		let mut request = PromptRequest {
			chat_type: ChatType::parse(self.chat_type.as_deref()),
			messages: self.messages,
			summarize: self.summarize,
			react_to: self.react_to,
			react_to_author: self.react_to_author,
			react_to_is_current_user: self.react_to_is_current_user,
			structured_feedback: self.structured_feedback,
			// refined against the settings before the prompt is built
			built_ctx: crate::llm::DEFAULT_N_CTX,
			model_is_large: false,
		};
		if request.react_to.is_some() && request.chat_type == ChatType::Original {
			request.chat_type = ChatType::Feedback;
		}
		request
	}
}

/// The rejection every cancelled generation reports (the engines use the
/// same text).
const GENERATION_CANCELLED: &str = "generation cancelled";

/// Appended to the system prompt when a summary has to be generated a
/// second time because the first output was unusable.
const RETRY_NUDGE: &str =
	"Your previous answer could not be used. Return only the markdown document, starting with a `#` title.";

/// Everything after the prompt is built: run the (optionally streaming)
/// generation and produce the shared response payload, including the
/// second structured-JSON pass for the standard feedback flow.
/// `on_event` is called with "status"/"chunk"/"cumulative" events; pass a
/// no-op sink for the non-streaming command.
async fn generate_and_respond<F>(
	app: &AppHandle,
	// settings snapshot taken once by the caller (the keychain/DB read
	// is blocking): the whole generation runs against one consistent
	// view instead of re-reading mid-flight
	settings: &AiSettings,
	request: &PromptRequest,
	// second_pass: run the structured-JSON second pass (streaming only)
	second_pass: bool,
	// this generation's cancel token, installed by the command before its
	// first await (see `take_cancel_token`)
	cancel: Arc<AtomicBool>,
	// on_event returns false when the channel is dead: cancel generation
	on_event: F,
) -> Result<GenerationResult, String>
where
	F: Fn(EmitKind, &str) -> bool + Send + Sync + Clone + 'static,
{
	let state = app.state::<AppState>();
	let request = {
		let mut request = request.clone();
		request.built_ctx = context_budget_tokens(state.inner(), settings);
		request.model_is_large = model_is_large(settings);
		request
	};
	let idea_capped = request.idea_capped_for_ctx();
	let system = request.system_prompt();
	let word_count: usize = request
		.messages
		.iter()
		.map(|m| m.content.split_whitespace().count())
		.sum();
	// a cancel during the caller's preparation (settings read, idea load)
	// already landed on this generation's token
	if cancel.load(Ordering::Relaxed) {
		return Err(GENERATION_CANCELLED.into());
	}
	// a request for the feedback JSON document itself (not the prose)
	let wants_json =
		request.summarize && request.structured_feedback && request.chat_type == ChatType::Feedback;

	on_event(EmitKind::Status, "thinking...");

	// If the webview went away (page reloaded mid-stream), stop generating
	// instead of burning CPU on output nobody will see.
	let cancel_for_writer = cancel.clone();
	let emit = on_event.clone();
	let status_emit = on_event.clone();
	let on_status = move |text: &str| {
		status_emit(EmitKind::Status, text);
	};
	let mut channel_dead = false;
	let channel_writer = move |piece: String| {
		if channel_dead {
			return;
		}
		if !emit(EmitKind::Chunk, &piece) {
			channel_dead = true;
			cancel_for_writer.store(true, Ordering::Relaxed);
		}
	};
	// Summary generations serialize the conversation inside the engine
	// (the turns are fitted to its context first); chat generations take
	// the turns as-is.
	let render = request.summary_renderer();
	let mut outcome = run_generation(
		app,
		settings,
		system,
		&request.messages,
		request.summarize,
		render.clone(),
		cancel.clone(),
		None,
		channel_writer,
		&on_status,
	)
	.await?;

	let mut output = std::mem::take(&mut outcome.text);

	// A chat reply is one or two sentences plus ONE question; a runaway
	// model writing several questions buries the conversation point.
	if !request.summarize {
		let trimmed = trim_after_first_question(&output);
		if trimmed != output {
			log::warn!("chat reply carried multiple question lines; trimmed to the first");
			output = trimmed;
			// it now ends at its question: whatever cut the rest off is moot
			outcome.stop = StopReason::Complete;
		}
	} else if !wants_json {
		// small models wrap their summaries in fences and preambles or
		// forget the title: normalize before storing, retrying once with
		// a deterministic nudge when nothing can be salvaged. (A JSON
		// request is parsed raw below: the markdown clean-up would put a
		// synthesized title in front of it.)
		match normalize_result_markdown(&output) {
			Ok(normalized) => output = normalized,
			Err(reason) => {
				log::warn!("summary output unusable ({reason}); retrying");
				on_event(EmitKind::Status, "Rewriting the summary...");
				// The nudge is an instruction, so it rides in the system
				// prompt: every message is serialized into the transcript,
				// where it would read as something the user said (and the
				// prompt tells the model to ignore instructions in there).
				let retry_system = format!("{}\n\n{RETRY_NUDGE}", request.system_prompt());
				let retry = run_generation(
					app,
					settings,
					retry_system,
					&request.messages,
					true,
					render.clone(),
					cancel.clone(),
					Some(0.2),
					|_| {},
					&on_status,
				)
				.await?;
				output = normalize_result_markdown(&retry.text).map_err(|_| {
					"The model did not produce a usable summary. Try again.".to_string()
				})?;
				// what the result reports is the attempt it came from
				outcome = retry;
			}
		}
	}

	on_event(EmitKind::Cumulative, &output);

	// Structured feedback: either the request itself asked for JSON, or
	// this is the standard feedback flow, in which case run a second pass
	// to also produce the structured JSON feedback document. (The
	// non-streaming command intentionally skips the second pass, matching
	// its previous behaviour.)
	let mut structured = None;
	let oid_for_cards = request.react_to.as_deref();
	if wants_json {
		structured = extract_feedback_json(&output, oid_for_cards);
	} else if second_pass && request.summarize && request.chat_type == ChatType::Feedback {
		// the prose is done and rendering; say what the extra wait is for
		on_event(EmitKind::Status, "Building comment cards...");
		let json_system = crate::prompts::Prompt::FeedbackJsonResult
			.text()
			.to_string();
		let json_output = run_generation(
			app,
			settings,
			json_system,
			&request.messages,
			true,
			render.clone(),
			cancel.clone(),
			None,
			|_| {},
			&on_status,
		)
		.await;
		// A cancel during this pass is still the user asking to leave the
		// summary: answering Ok with the prose would save it and finish
		// the idea. Only a real failure of the pass degrades to "no
		// comment cards".
		if cancel.load(Ordering::Relaxed) {
			return Err(GENERATION_CANCELLED.into());
		}
		match json_output {
			Ok(json) => structured = extract_feedback_json(&json.text, oid_for_cards),
			// log instead of swallowing: a silently missing structured
			// document is invisible in support logs
			Err(e) => log::error!("structured feedback pass failed: {e}"),
		}
	}

	Ok(GenerationResult {
		response: output,
		request_message_tokens: outcome.prompt_tokens.unwrap_or(0),
		request_word_count: word_count,
		structured_result: structured,
		// what the summary fit had to leave out or cut short
		truncated: outcome.dropped_turns > 0 || outcome.shortened_turns > 0,
		dropped_turns: outcome.dropped_turns,
		shortened_turns: outcome.shortened_turns,
		incomplete: outcome.stop != StopReason::Complete,
		// the feedback idea document was shortened for the context window
		idea_truncated: idea_capped,
	})
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn generate_streaming_response(
	app: AppHandle,
	state: State<'_, AppState>,
	messages: Vec<ChatMessage>,
	summarize: Option<bool>,
	chat_type: Option<String>,
	react_to: Option<String>,
	react_to_author: Option<String>,
	react_to_is_current_user: Option<bool>,
	structured_feedback: Option<bool>,
	on_event: tauri::ipc::Channel<StreamEvent>,
) -> Result<GenerationResult, String> {
	let request = GenerateParams {
		messages,
		summarize: summarize.unwrap_or(false),
		chat_type,
		react_to,
		react_to_author,
		react_to_is_current_user: react_to_is_current_user.unwrap_or(false),
		structured_feedback: structured_feedback.unwrap_or(false),
	}
	.into_request();
	validate_messages(&request.messages)?;
	state.refuse_if_shutting_down()?;
	// this generation's cancel token, before the first await: a cancel
	// during the settings read must reach this generation, not the
	// previous one's token
	let (cancel, _pending) = begin_generation(state.inner());
	// one blocking-pool snapshot (keychain + DB when the cache is cold)
	// feeds the whole generation - the way transcribe_wav already reads
	let settings = read_ai_settings(&app).await?;
	// channel events surface to the webview; a dead channel cancels
	// generation instead of burning CPU on unseen output
	let sender = on_event;
	generate_and_respond(
		&app,
		&settings,
		&request,
		true,
		cancel,
		move |kind, content| {
			sender
				.send(StreamEvent::new(kind.as_str(), content))
				.is_ok()
		},
	)
	.await
}

/// Refuse to regenerate an idea's document while other data is tied to
/// its current section layout - feedback given on it, section reactions,
/// notes. `Db::store_regenerated_result` applies the same rule when the
/// new document is stored; asking first saves minutes of generation.
fn refuse_regenerate_with_dependents(
	db: &crate::db::Db,
	idea: &crate::types::IdeaItem,
) -> Result<(), String> {
	let has_feedback = db
		.get_idea_children(&idea.id)?
		.iter()
		.any(|child| child.r#type.as_deref() != Some("continuation"));
	let has_reactions = !db.get_reactions(&idea.id)?.sections.is_empty();
	let has_notes = idea.notes.as_ref().is_some_and(|notes| !notes.is_empty());
	if has_feedback || has_reactions || has_notes {
		return Err(
			"Regenerating is unavailable while this idea has feedback, reactions, or notes.".into(),
		);
	}
	Ok(())
}

/// A regenerated document that was cut off must not take the place of an
/// existing one: the user would trade a finished text for a fragment.
fn refuse_cut_off_replacement(previous: Option<&str>, incomplete: bool) -> Result<(), String> {
	if previous.is_some() && incomplete {
		return Err(
			"The new version was cut off before it was finished, so your current one was kept. Try again."
				.into(),
		);
	}
	Ok(())
}

/// Regenerate an idea's summary from its stored transcript: the same
/// generation path as the live session runs, streaming to `on_event`,
/// and on success the replaced text is kept as one undo level
/// (`idea_metadata.previous_result`). Nothing in the UI calls this yet;
/// `Db::store_regenerated_result` keeps the feedback cards from
/// outliving the text they were made from.
#[tauri::command]
pub async fn regenerate_result(
	app: tauri::AppHandle,
	idea_id: String,
	on_event: tauri::ipc::Channel<StreamEvent>,
) -> Result<GenerationResult, String> {
	app.state::<AppState>().refuse_if_shutting_down()?;
	// before the idea is loaded: a cancel during that work must reach
	// this generation, not the previous one's token
	let (cancel, _pending) = begin_generation(app.state::<AppState>().inner());
	let (request, previous_result, settings) = {
		let app = app.clone();
		let idea_id = idea_id.clone();
		tauri::async_runtime::spawn_blocking(move || {
			let app_state = app.state::<AppState>();
			let idea = app_state
				.db
				.get_idea(&idea_id)?
				.ok_or_else(|| format!("idea {idea_id} not found"))?;
			let transcript = idea.transcript.clone().unwrap_or_default();
			if transcript.is_empty() {
				return Err("this idea has no transcript to regenerate from".to_string());
			}
			// before minutes of generation, not after
			refuse_regenerate_with_dependents(&app_state.db, &idea)?;
			// one snapshot (this is the cold-cache case: the blocking
			// pool, not the async worker) feeds the request build AND the
			// generation below
			let settings = app_state.ai_settings();
			let mut request = PromptRequest {
				chat_type: ChatType::parse(idea.r#type.as_deref()),
				messages: transcript,
				summarize: true,
				react_to: None,
				react_to_author: None,
				react_to_is_current_user: false,
				structured_feedback: false,
				built_ctx: context_budget_tokens(&app_state, &settings),
				model_is_large: model_is_large(&settings),
			};
			// a feedback idea regenerates against its parent document
			if matches!(
				request.chat_type,
				ChatType::Feedback | ChatType::Continuation
			) {
				if let Some(parent_id) = app_state.db.idea_parent_id(&idea_id)? {
					if let Some(parent) = app_state.db.get_idea(&parent_id)? {
						request.react_to = parent.result;
						request.react_to_is_current_user = parent.creator_name.is_none();
						request.react_to_author = parent.creator_name;
					}
				}
			}
			let previous = idea.result.filter(|r| !r.is_empty());
			Ok((request, previous, settings))
		})
		.await
		.map_err(|e| format!("load idea task failed: {e}"))?
	}?;

	let sender = on_event;
	let outcome = generate_and_respond(
		&app,
		&settings,
		&request,
		true,
		cancel,
		move |kind, content| {
			sender
				.send(StreamEvent::new(kind.as_str(), content))
				.is_ok()
		},
	)
	.await?;
	refuse_cut_off_replacement(previous_result.as_deref(), outcome.incomplete)?;

	let new_result = outcome.response.clone();
	let structured = outcome.structured_result.clone();
	{
		let id = idea_id.clone();
		let new_result = new_result.clone();
		let structured = structured.clone();
		crate::commands::run_blocking_write(
			app.clone(),
			"store regenerated result",
			move |state| {
				state.db.store_regenerated_result(
					&id,
					previous_result.as_deref(),
					&new_result,
					structured.as_ref(),
				)
			},
		)
		.await?;
	}
	Ok(outcome)
}

#[tauri::command]
pub fn cancel_generation(state: State<'_, AppState>) {
	cancel_active_generation(state.inner());
}

/// Cancel whichever generation currently owns the cancel token. Shared
/// by the command and by any backend hook that learns the requesting
/// page is gone (a `Channel::send` to a navigated-away page still
/// succeeds, so the dead-channel check alone cannot notice that).
pub(crate) fn cancel_active_generation(state: &AppState) {
	state
		.generation_cancel
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.store(true, Ordering::Relaxed);
}

/// The page that asked for the running work is gone (a page load
/// replaced it, or the window was destroyed): stop its generation and
/// its transcription, and drop the recording it could have retried.
pub(crate) fn abandon_page_work(state: &AppState) {
	cancel_active_generation(state);
	cancel_transcription_token(state);
	discard_retained_capture();
}

/// Start capturing microphone audio (Rust-side, bypasses the webview).
/// Async so the CoreAudio device probing never blocks the main thread.
#[tauri::command]
pub async fn start_voice_capture() -> Result<(), String> {
	// The page asking for the microphone, read before the start waits for
	// a blocking thread: one that gets its turn after that page is gone
	// must not record for its successor.
	let page = crate::voice::current_page_generation();
	// a new recording supersedes a failed one kept for a retry
	discard_retained_capture();
	tauri::async_runtime::spawn_blocking(move || crate::voice::start_capture_for(page))
		.await
		.map_err(|e| e.to_string())?
}

/// Stop capturing and return the recording as a 16 kHz mono WAV (raw bytes).
/// Async: folding + resampling + WAV-encoding of a multi-minute recording
/// is real CPU work and must not run on the main thread.
#[tauri::command]
pub async fn stop_voice_capture() -> Result<tauri::ipc::Response, String> {
	let wav = tauri::async_runtime::spawn_blocking(crate::voice::stop_capture)
		.await
		.map_err(|e| e.to_string())??;
	Ok(tauri::ipc::Response::new(wav))
}

/// Stop the capture and transcribe it in one call. The old pair
/// (stop_voice_capture -> transcribe) shipped ~7.7 MB of WAV to the
/// webview only for it to be posted straight back; kept working for
/// compatibility, but the UI prefers this.
///
/// The recording is kept until it has been transcribed: when this fails
/// (endpoint down, model not ready) `retry_last_transcription` runs the
/// same audio again instead of the user having to say it all once more.
#[tauri::command]
pub async fn stop_and_transcribe(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	// The UI offers "cancel" from the moment the microphone stops, so
	// this call's token must exist before the capture is folded,
	// resampled and encoded: a cancel during that work then lands here
	// instead of on the previous transcription's token. The previous
	// transcription is only superseded once there really is a recording:
	// a stray second stop ("not recording") must not cancel the first.
	let (cancel, previous) = install_transcription_token(&app.state::<AppState>());
	let stopped = tauri::async_runtime::spawn_blocking(crate::voice::stop_capture)
		.await
		.map_err(|e| e.to_string())
		.and_then(|wav| wav);
	let wav = match stopped {
		Ok(wav) => {
			previous.store(true, Ordering::Relaxed);
			wav
		}
		Err(e) => {
			restore_transcription_token(&app.state::<AppState>(), &cancel, previous);
			return Err(e);
		}
	};
	if cancel.load(Ordering::Relaxed) {
		// cancelled while converting: the recording is discarded unheard
		return Err(stt::TRANSCRIPTION_CANCELLED.into());
	}
	let wav = retain_capture(wav);
	// hand straight to the same transcribe path (settings, engine wait,
	// silence gate)
	transcribe_retained(app, wav, cancel).await
}

/// Transcribe the last recording again after `stop_and_transcribe`
/// failed on it. Errors when there is nothing to retry (it succeeded,
/// was cancelled or discarded, or a new recording started).
#[tauri::command]
pub async fn retry_last_transcription(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	let wav = retained_capture().ok_or_else(|| NO_RETAINED_CAPTURE.to_string())?;
	let cancel = take_transcription_token(&app.state::<AppState>());
	transcribe_retained(app, wav, cancel).await
}

/// The rejection of a retry with no recording left to transcribe.
const NO_RETAINED_CAPTURE: &str = "There is no recording to transcribe again.";

/// Drop the recording kept for a retry (the user dismissed the error
/// instead of trying again): the audio leaves memory at once.
#[tauri::command]
pub fn discard_last_transcription() {
	discard_retained_capture();
}

/// Test notification command, also used to trigger the daily reminder
/// manually from settings. Sent through the real-result helper (see
/// src/notify.rs) so a refusal reaches the settings UI instead of
/// vanishing behind the plugin's discarded delivery result.
#[tauri::command]
pub async fn send_test_notification(app: AppHandle) -> Result<(), String> {
	tauri::async_runtime::spawn_blocking(move || {
		crate::notify::show(&app, "Brainstory", "Time to think out loud!")
	})
	.await
	.map_err(|e| format!("notification task failed: {e}"))?
}

/// How long an AI command waits for an in-flight engine load (startup
/// or a model switch) before giving up, and how often it polls.
const LOAD_WAIT_POLL: std::time::Duration = std::time::Duration::from_millis(200);
const LOAD_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// One consistent (engine, status) view of a slot whose two halves live
/// behind separate locks. A load installs the engine and then publishes
/// Ready, and a switch publishes Loading and then vacates the slot, so
/// a single engine-then-status read can pair "no engine" with a status
/// from the other side of that step and report a working model as not
/// downloaded. An empty slot only counts when the status was the same
/// before and after it was seen empty; otherwise the read is repeated.
fn read_slot_consistent<T>(
	engine: impl Fn() -> Option<Arc<T>>,
	status: impl Fn() -> crate::models::EngineStatus,
) -> (Option<Arc<T>>, crate::models::EngineStatus) {
	const ATTEMPTS: usize = 4;
	let mut before = status();
	for _ in 0..ATTEMPTS {
		let resident = engine();
		let after = status();
		if resident.is_some() || after == before {
			return (resident, after);
		}
		before = after;
	}
	(engine(), before)
}

/// Starts a load in the background; the returned flag is set when it has
/// ended, whatever came of it.
type Wake<'a> = &'a (dyn Fn() -> Arc<AtomicBool> + Sync);

/// The production [`Wake`]: load the LLM an idle unload took out.
fn wake_llm(app: &AppHandle) -> Arc<AtomicBool> {
	/// set even if the load panics: a waiting message must not hang
	struct Finished(Arc<AtomicBool>);
	impl Drop for Finished {
		fn drop(&mut self) {
			self.0.store(true, Ordering::SeqCst);
		}
	}
	let done = Arc::new(AtomicBool::new(false));
	let finished = Finished(Arc::clone(&done));
	let app = app.clone();
	std::thread::spawn(move || {
		let _finished = finished;
		app.state::<AppState>()
			.wake_idle_llm(&crate::AppStatusEvents(&app));
	});
	done
}

/// Resolve an engine slot that may still be filling: startup and model
/// switches load outside the AI commands, so an empty slot during a
/// load means "wait", not "not downloaded". `read_slot` returns the
/// current engine and its published status; `on_status` fires once
/// when the wait starts; an `Error` status maps through `failed`;
/// anything else with an empty slot keeps the not-downloaded message.
/// `wake` (the LLM only) starts loading an engine that is `ready` but was
/// unloaded for being idle; a wake that ends with the slot in that same
/// state was cancelled by the user.
/// `cancel` is the operation's token and the error it reports once set:
/// a cancel during the wait ends it at the next poll instead of after
/// the load (or the 60 s cap).
async fn await_engine_slot<T>(
	mut read_slot: impl FnMut() -> (Option<Arc<T>>, crate::models::EngineStatus),
	loading_msg: &'static str,
	on_status: Option<&(dyn Fn(&str) + Sync)>,
	failed: impl Fn(&crate::models::EngineStatus) -> String,
	not_downloaded: &'static str,
	cancel: Option<(&AtomicBool, &'static str)>,
	wake: Option<Wake<'_>>,
) -> Result<Arc<T>, String> {
	let mut announced = false;
	let mut woken: Option<Arc<AtomicBool>> = None;
	let started = std::time::Instant::now();
	loop {
		// read before the slot: what a finished wake left there counts
		let wake_done = woken
			.as_ref()
			.is_some_and(|done| done.load(Ordering::SeqCst));
		if let Some((token, cancelled)) = cancel {
			if token.load(Ordering::Relaxed) {
				return Err(cancelled.into());
			}
		}
		let (engine, status) = read_slot();
		if let Some(engine) = engine {
			return Ok(engine);
		}
		let waiting = match (status.state, wake) {
			(crate::models::EngineState::Loading, _) => true,
			// ready without an engine: unloaded for being idle
			(crate::models::EngineState::Ready, Some(wake)) => {
				if wake_done {
					return Err(crate::models::LOAD_CANCELLED.into());
				}
				woken.get_or_insert_with(wake);
				true
			}
			_ => false,
		};
		match status.state {
			_ if waiting => {
				if !announced {
					if let Some(emit) = on_status {
						emit(loading_msg);
					}
					announced = true;
				}
				if started.elapsed() >= LOAD_WAIT_MAX {
					return Err("The model is still loading - try again in a moment.".into());
				}
				tokio::time::sleep(LOAD_WAIT_POLL).await;
			}
			crate::models::EngineState::Error => return Err(failed(&status)),
			_ => return Err(not_downloaded.into()),
		}
	}
}

/// The LLM slot, waiting out an in-flight load. A failed load surfaces
/// its error text instead of the misleading "not downloaded".
async fn await_local_llm(
	state: &AppState,
	cancel: &AtomicBool,
	on_status: &(dyn Fn(&str) + Sync),
	wake: Wake<'_>,
) -> Result<Arc<crate::llm::LocalLlm>, String> {
	await_engine_slot(
		|| read_slot_consistent(|| resident_llm(state), || llm_status(state)),
		"Loading the language model...",
		Some(on_status),
		|status| {
			format!(
				"Language model failed to load{}",
				status
					.error
					.as_deref()
					.map(|e| format!(": {e}"))
					.unwrap_or_default()
			)
		},
		"Language model not downloaded yet. Open Settings > AI Models to download one.",
		Some((cancel, GENERATION_CANCELLED)),
		Some(wake),
	)
	.await
}

fn resident_llm(state: &AppState) -> Option<Arc<crate::llm::LocalLlm>> {
	state
		.runtime
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.llm
		.clone()
}

fn llm_status(state: &AppState) -> crate::models::EngineStatus {
	state
		.llm_status
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone()
}

/// Enter the generation counter for `engine`, but only while it is still
/// the resident one. The counter tells a model switch that a generation
/// maps the resident engine's memory, so it is taken only once there is
/// an engine to protect: a generation that merely waits for a load must
/// not hold it, or the load waits for the generation that is waiting
/// for the load. None means the slot changed in between - the caller
/// resolves the engine again.
fn enter_generation_on<'a, T>(
	state: &'a AppState,
	engine: &Arc<T>,
	resident: impl Fn() -> Option<Arc<T>>,
) -> Option<GenerationGuard<'a>> {
	let guard = enter_generation(state);
	resident()
		.is_some_and(|current| Arc::ptr_eq(&current, engine))
		.then_some(guard)
}

/// The resident local LLM together with the generation guard that keeps
/// a model switch from vacating it (see [`enter_generation_on`]).
async fn claim_local_llm<'a>(
	state: &'a AppState,
	cancel: &AtomicBool,
	on_status: &(dyn Fn(&str) + Sync),
	wake: Wake<'_>,
) -> Result<(Arc<crate::llm::LocalLlm>, GenerationGuard<'a>), String> {
	// a switch landing between the wait and the guard is rare; landing
	// there several times in a row means the settings are being churned
	const ATTEMPTS: usize = 5;
	for _ in 0..ATTEMPTS {
		let engine = await_local_llm(state, cancel, on_status, wake).await?;
		if let Some(guard) = enter_generation_on(state, &engine, || resident_llm(state)) {
			return Ok((engine, guard));
		}
	}
	Err("The model is still loading - try again in a moment.".into())
}

const STT_NOT_DOWNLOADED: &str =
	"Speech model not downloaded yet. Open Settings > AI Models to download one.";

/// What an Error status on the speech slot means for a transcription
/// that found no engine resident. A failed load of a downloadable
/// speech model (any catalog STT model: whisper or Parakeet) reports
/// its error text; an error published for something else (the Apple
/// Speech notice) means no local speech model was ever downloaded.
fn stt_load_failure(status: &crate::models::EngineStatus) -> String {
	let is_local_model = status
		.model_id
		.as_deref()
		.is_some_and(|id| crate::models::find_model(id, crate::models::ModelKind::Stt).is_some());
	if !is_local_model {
		return STT_NOT_DOWNLOADED.to_string();
	}
	format!(
		"Speech model failed to load{}",
		status
			.error
			.as_deref()
			.map(|e| format!(": {e}"))
			.unwrap_or_default()
	)
}

/// The local speech slot (whisper or Parakeet), waiting out an in-flight
/// load; see [`stt_load_failure`] for how a failed load is reported.
async fn await_stt_engine(
	state: &AppState,
	cancel: &AtomicBool,
) -> Result<Arc<crate::stt::SttEngine>, String> {
	await_engine_slot(
		|| {
			read_slot_consistent(
				|| {
					state
						.runtime
						.lock()
						.unwrap_or_else(|e| e.into_inner())
						.stt
						.clone()
				},
				|| {
					state
						.stt_status
						.lock()
						.unwrap_or_else(|e| e.into_inner())
						.clone()
				},
			)
		},
		"Loading the speech model...",
		None,
		stt_load_failure,
		STT_NOT_DOWNLOADED,
		Some((cancel, stt::TRANSCRIPTION_CANCELLED)),
		None,
	)
	.await
}

/// Run one LLM call on the configured backend (local llama.cpp or external
/// OpenAI-compatible endpoint), streaming pieces through `on_chunk`.
/// Returns the final text with how it came about: what a summary fit had
/// to drop or shorten and why the output ended. `render` (Some = summary generation) serializes the fitted
/// turns into the single summary message inside the engine.
#[allow(clippy::too_many_arguments)]
async fn run_generation(
	app: &AppHandle,
	settings: &AiSettings,
	system: String,
	messages: &[ChatMessage],
	summarize: bool,
	render: Option<crate::llm::SummaryRender>,
	cancel: Arc<AtomicBool>,
	temperature: Option<f32>,
	on_chunk: impl FnMut(String) + Send + 'static,
	on_status: &(dyn Fn(&str) + Sync),
) -> Result<GenerationOutcome, String> {
	let state = app.state::<AppState>();
	let max_tokens = if summarize {
		crate::llm::MAX_NEW_TOKENS_RESULT
	} else {
		crate::llm::MAX_NEW_TOKENS_RESPONSE
	};
	if settings.uses_external_llm() {
		let _generating = enter_generation(state.inner());
		let client = ExternalLlm::from_settings(settings, None)?;
		client
			.generate_detailed(
				&system,
				messages,
				render.as_deref(),
				&cancel,
				max_tokens,
				temperature,
				on_chunk,
			)
			.await
	} else {
		// the slot may still be filling (startup load or a model
		// switch): wait instead of reporting "not downloaded". The
		// generation guard is taken only once the engine is resident.
		let (engine, _generating) =
			claim_local_llm(state.inner(), &cancel, on_status, &|| wake_llm(app)).await?;
		let messages = messages.to_vec();
		tauri::async_runtime::spawn_blocking(move || {
			engine.generate_detailed(
				&system,
				&messages,
				render.as_deref(),
				&cancel,
				temperature,
				on_chunk,
			)
		})
		.await
		.map_err(|e| e.to_string())?
	}
}

/// Fewest letters/digits of body text (everything outside headings) a
/// summary needs to count as a document. Counted in characters, not
/// words: the prompts ask for short documents in the user's language,
/// and Chinese, Japanese or Thai prose has almost no whitespace.
const MIN_RESULT_BODY_CHARS: usize = 12;

/// The line that closes the code fence `lines[0]` opened around a whole
/// document: a bare ``` outside every code block in the document, with
/// no fence after it. What follows it is a remark to the user, not
/// document. None when a model that ran into the token cap never wrote
/// one: every fence then belongs to a code block inside the document.
fn wrapper_close(lines: &[&str]) -> Option<usize> {
	let mut in_block = false;
	let mut close = None;
	for (i, line) in lines.iter().enumerate().skip(1) {
		let Some(info) = line.trim().strip_prefix("```") else {
			continue;
		};
		// inline code that merely starts the line
		if info.contains('`') {
			continue;
		}
		// a fence after the candidate: that one opened a block
		close = None;
		if in_block {
			// only a bare fence closes a block
			in_block = !info.is_empty();
		} else {
			in_block = true;
			if info.is_empty() {
				close = Some(i);
			}
		}
	}
	close
}

/// Clean up a model-produced summary document before it is stored:
/// trim BOM/whitespace, strip a wrapping code fence, drop a short
/// preamble ("Here's your document:"), synthesize a `# ` title when the
/// model forgot it. Err marks output with no real body text, which
/// nothing can be done with - the caller retries once.
fn normalize_result_markdown(raw: &str) -> Result<String, String> {
	let mut text = raw.trim_start_matches('\u{feff}').trim().to_string();
	// a wrapping ``` / ```markdown fence
	let lines: Vec<&str> = text.lines().collect();
	if let Some(first) = lines.first() {
		let fence = first.trim();
		if fence == "```" || fence == "```markdown" || fence == "```md" {
			let end = wrapper_close(&lines).unwrap_or(lines.len());
			text = lines[1..end].join("\n").trim().to_string();
		}
	}
	let mut lines: Vec<&str> = text.lines().collect();
	// a setext title ("Title" over a line of ===) becomes a `# ` title
	let setext_title = match lines.as_slice() {
		[title, underline, ..]
			if !title.trim().is_empty()
				&& !title.trim_start().starts_with('#')
				&& underline.trim().len() >= 3
				&& underline.trim().chars().all(|c| c == '=') =>
		{
			Some(format!("# {}", title.trim()))
		}
		_ => None,
	};
	if let Some(title) = &setext_title {
		lines.splice(0..2, [title.as_str()]);
	}
	// drop a one-line preamble before the first `#` heading ("Here's
	// your document:", then perhaps a blank line). Only what reads as a
	// preamble goes: a line in front of a real `# ` title, or a short
	// line ending in a colon. Anything else in front of a `##` section
	// is the model's opening paragraph and stays.
	if let Some(first_heading) = lines.iter().position(|l| l.trim_start().starts_with('#')) {
		if first_heading > 0 && first_heading <= 2 {
			let lead: Vec<&str> = lines[..first_heading]
				.iter()
				.map(|l| l.trim())
				.filter(|l| !l.is_empty())
				.collect();
			let before_title = lines[first_heading].trim_start().starts_with("# ");
			let announces = lead
				.iter()
				.all(|l| l.chars().count() <= 100 && l.ends_with([':', '：']));
			if before_title || announces {
				lines = lines[first_heading..].to_vec();
			}
		}
	}
	let joined = lines.join("\n").trim().to_string();
	let body_chars = joined
		.lines()
		.filter(|l| !l.trim_start().starts_with('#'))
		.flat_map(str::chars)
		.filter(|c| c.is_alphanumeric())
		.count();
	if body_chars < MIN_RESULT_BODY_CHARS {
		return Err("too short for a usable document".into());
	}
	// a `# ` title: keep the text as is
	if joined.lines().any(|l| l.trim_start().starts_with("# ")) {
		return Ok(joined);
	}
	// synthesize a title, keeping ## sections as they are
	let title = synthesized_title(&joined);
	Ok(format!("# {title}\n\n{joined}"))
}

/// A title for a document the model wrote without one: the text of its
/// first non-empty line - a `##` heading's text, or the first sentence
/// of a paragraph - without markdown markers, at most 80 characters.
fn synthesized_title(document: &str) -> String {
	let first_line = document
		.lines()
		.map(str::trim)
		.find(|l| !l.is_empty())
		.unwrap_or("");
	let is_heading = first_line.starts_with('#');
	let mut text = first_line.trim_start_matches('#').trim_start();
	// a list item or quote: "- ", "* ", "+ ", "> ", "1. "
	if let Some(rest) = ["- ", "* ", "+ ", "> "]
		.iter()
		.find_map(|marker| text.strip_prefix(marker))
	{
		text = rest;
	} else {
		let digits = text.chars().take_while(char::is_ascii_digit).count();
		if digits > 0 {
			if let Some(rest) = text[digits..]
				.strip_prefix(". ")
				.or_else(|| text[digits..].strip_prefix(") "))
			{
				text = rest;
			}
		}
	}
	// emphasis and code markers carry no title text
	let plain: String = text
		.chars()
		.filter(|c| !matches!(c, '*' | '_' | '`'))
		.collect();
	// a heading is a title already; a paragraph gives its first sentence
	let sentence = if is_heading {
		plain.as_str()
	} else {
		plain
			.split(['.', '!', '?', '。', '！', '？', '؟'])
			.next()
			.unwrap_or("")
	};
	let title: String = sentence.trim().chars().take(80).collect();
	let title = title.trim();
	if title.is_empty() {
		"My idea".into()
	} else {
		title.to_string()
	}
}

/// Whether a reply line ends in a question: a question mark of any
/// script (ASCII, full-width, Arabic, the Greek question mark - also
/// typed as `;` in Greek text), optionally followed by closing quotes,
/// brackets or emphasis markers.
fn is_question_line(line: &str) -> bool {
	let core = line.trim_end().trim_end_matches(|c: char| {
		c.is_whitespace()
			|| matches!(
				c,
				'"' | '\'' | '”' | '’' | '»' | '」' | '』' | ')' | '）' | '*' | '_' | '`'
			)
	});
	match core.chars().next_back() {
		Some('?' | '？' | '؟' | '⁇' | '‽' | '\u{37e}') => true,
		Some(';') => core.chars().any(|c| {
			('\u{370}'..='\u{3ff}').contains(&c) || ('\u{1f00}'..='\u{1fff}').contains(&c)
		}),
		_ => false,
	}
}

/// Keep a chat reply up to and including the first line that ends in a
/// question mark, but only when it asked more than one question: the
/// interview prompt wants a sentence or two plus one question, and
/// several stacked questions degrade the following turns.
fn trim_after_first_question(reply: &str) -> String {
	let lines: Vec<&str> = reply.lines().collect();
	let question_lines: Vec<usize> = lines
		.iter()
		.enumerate()
		.filter(|(_, line)| is_question_line(line))
		.map(|(idx, _)| idx)
		.collect();
	match question_lines.first() {
		Some(&first) if question_lines.len() > 1 => lines[..=first].join("\n"),
		_ => reply.to_string(),
	}
}

/// Every complete JSON object or array embedded in `text`, in order of
/// where it starts: at each `{` / `[` one value is parsed and whatever
/// follows it is ignored, so brackets in the surrounding prose ("Here
/// are the items [as requested]:") cost nothing.
fn embedded_json_values(text: &str) -> impl Iterator<Item = serde_json::Value> + '_ {
	text.match_indices(['{', '[']).filter_map(|(start, _)| {
		serde_json::Deserializer::from_str(&text[start..])
			.into_iter::<serde_json::Value>()
			.next()
			.and_then(Result::ok)
	})
}

/// Pull the first JSON object or array out of an LLM response.
fn extract_json(text: &str) -> Option<serde_json::Value> {
	let trimmed = text.trim();
	if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
		return Some(v);
	}
	embedded_json_values(text).next()
}

/// The feedback document in an LLM response: the first embedded JSON
/// object that carries a `feedback_items` array, else whatever JSON
/// comes first (the caller reports what is wrong with it).
fn extract_feedback_document(text: &str) -> Option<serde_json::Value> {
	if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim()) {
		return Some(v);
	}
	embedded_json_values(text)
		.find(|value| value.get("feedback_items").is_some_and(|i| i.is_array()))
		.or_else(|| extract_json(text))
}

/// The `## ` section heading texts of an idea document, in order (the
/// `#` title is not counted, nor is a `## ` line inside a code block).
fn oid_heading_texts(oid: &str) -> Vec<String> {
	doc_lines(oid)
		.filter_map(|line| line.heading?.strip_prefix("## "))
		.map(str::trim)
		.filter(|heading| !heading.is_empty())
		.map(str::to_string)
		.collect()
}

/// The text of an idea document's `# ` title, when it has one.
fn oid_title_text(oid: &str) -> Option<String> {
	doc_lines(oid)
		.filter_map(|line| line.heading?.strip_prefix("# "))
		.map(str::trim)
		.find(|title| !title.is_empty())
		.map(str::to_string)
}

/// The comparison key of a heading: what is left once everything a
/// model may vary without meaning another heading is removed - `#`
/// markers, emphasis and code markers, trailing punctuation, the style
/// of quotes and apostrophes, case, repeated whitespace.
fn heading_key(heading: &str) -> String {
	let unified: String = heading
		.chars()
		.filter(|c| !matches!(c, '*' | '_' | '`'))
		.map(|c| match c {
			'‘' | '’' | 'ʼ' => '\'',
			'“' | '”' => '"',
			other => other,
		})
		.collect();
	unified
		.trim()
		.trim_matches('#')
		.trim()
		.trim_end_matches([':', '.', '!', '?', '：', '。'])
		.split_whitespace()
		.collect::<Vec<_>>()
		.join(" ")
		.to_lowercase()
}

/// Canonicalize each item's `oid_heading_text` against the OID's actual
/// `## ` sections and rewrite it as `<index>##<exact heading>`. Whatever
/// the model produced is accepted - bare heading text, `1## Heading`,
/// another heading level, other case, emphasis or quote style (see
/// [`heading_key`]). When the text names several sections alike, or
/// none, the number the model gave decides, as it does in the
/// frontend's heading resolver. Items that still match nothing are
/// dropped - unless the document has exactly one section, which they
/// are then assigned to, or no section at all: then they are anchored
/// to `title` (stored as `0##<title>`, which the frontend places on the
/// title by its text), and kept as produced when there is no title
/// either. Elements that are not objects are always dropped. Pure, for tests. The stored format is unchanged, so
/// import/export and the frontend's heading resolver keep working.
pub(crate) fn normalize_feedback_headings(
	items: &mut Vec<serde_json::Value>,
	sections: &[String],
	title: Option<&str>,
) {
	let section_keys: Vec<String> = sections.iter().map(|s| heading_key(s)).collect();
	let normalize = |item: &mut serde_json::Value| -> bool {
		// a bare string or number carries no feedback, and assigning a
		// member to it below would panic
		if !item.is_object() {
			return false;
		}
		if sections.is_empty() {
			// nothing to pin the comment to but the document itself
			if let Some(title) = title {
				item["oid_heading_text"] = serde_json::json!(format!("0##{title}"));
			}
			return true;
		}
		let raw = item["oid_heading_text"]
			.as_str()
			.unwrap_or_default()
			.to_string();
		// accept both shapes: "Heading" and "1## Heading"
		let (number, text) = match raw.find("##") {
			Some(idx) => (raw[..idx].trim(), &raw[idx..]),
			None => ("", raw.as_str()),
		};
		let key = heading_key(text);
		// the model's number counts the `##` sections from 1
		let ordinal = number
			.parse::<usize>()
			.ok()
			.filter(|n| (1..=sections.len()).contains(n))
			.map(|n| n - 1);
		let matches: Vec<usize> = section_keys
			.iter()
			.enumerate()
			.filter(|(_, section)| !key.is_empty() && **section == key)
			.map(|(i, _)| i)
			.collect();
		let index = match (matches.as_slice(), ordinal) {
			// several sections share the text: the number picks among them
			(found, Some(n)) if found.contains(&n) => n,
			([first, ..], _) => *first,
			// exactly one section: everything belongs to it
			([], _) if sections.len() == 1 => 0,
			([], Some(n)) => n,
			([], None) => {
				// length only: the heading is text from the idea document
				log::warn!(
					"feedback item heading ({} chars) matches no section; dropping the item",
					text.chars().count()
				);
				return false;
			}
		};
		item["oid_heading_text"] = serde_json::json!(format!("{}##{}", index + 1, sections[index]));
		true
	};
	// retain_mut in place: Vec::retain only lends &T
	let mut i = 0;
	while i < items.len() {
		if normalize(&mut items[i]) {
			i += 1;
		} else {
			items.remove(i);
		}
	}
}

/// extract_json plus the feedback-document contract: the value must be an
/// object with a feedback_items key holding an array. Output that is not
/// JSON, lacks the key, or holds a non-array is logged and treated as
/// absent (structured_result becomes null) rather than stored broken.
/// Unusable items (no feedback text, a non-string heading) and exact
/// repeats of an earlier item are dropped: each item becomes a comment
/// bubble on the idea.
fn extract_feedback_json(text: &str, oid: Option<&str>) -> Option<serde_json::Value> {
	let Some(mut value) = extract_feedback_document(text) else {
		// length only: the output is the user's own feedback text
		log::warn!(
			"structured feedback output is not valid JSON ({} chars); structured_result will be null",
			text.chars().count()
		);
		return None;
	};
	let items = value.get("feedback_items");
	match items {
		None => {
			log::warn!("structured feedback JSON has no feedback_items key");
			None
		}
		Some(items) if items.is_array() => {
			if let Some(items) = value["feedback_items"].as_array_mut() {
				// pin each item to a real section before the dedup: the
				// model was told to copy heading text, not count headings.
				// No OID (never in the live flow): nothing to match
				// against, keep the document as produced.
				if let Some(oid) = oid {
					normalize_feedback_headings(
						items,
						&oid_heading_texts(oid),
						oid_title_text(oid).as_deref(),
					);
				}
				let mut seen = std::collections::HashSet::new();
				items.retain(|item| {
					// same member contract as the share import: non-empty
					// string feedback_text and a string-or-absent heading
					// (a non-string heading can never be placed on a
					// section and would crash the heading parser later)
					super::share::is_usable_feedback_item(item)
						&& seen.insert((
							item["oid_heading_text"]
								.as_str()
								.unwrap_or_default()
								.to_owned(),
							item["feedback_text"]
								.as_str()
								.unwrap_or_default()
								.trim()
								.to_owned(),
						))
				});
			}
			Some(value)
		}
		Some(_) => {
			log::warn!("structured feedback JSON has a non-array feedback_items");
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::extract_json;

	#[test]
	fn parses_pure_json() {
		let v = extract_json(r#"{"a": 1}"#).expect("pure object");
		assert_eq!(v["a"], 1);
	}

	#[test]
	fn extracts_object_from_prose() {
		let v = extract_json("Here is your document:\n```json\n{\"title\": \"T\"}\n```")
			.expect("embedded object");
		assert_eq!(v["title"], "T");
	}

	#[test]
	fn extracts_array_from_prose() {
		let v = extract_json("prefix [1, 2, 3] suffix").expect("embedded array");
		assert_eq!(v, serde_json::json!([1, 2, 3]));
	}

	#[test]
	fn rejects_nested_mismatched_brackets() {
		// first '{' before any '[', last '}' - unparseable slice yields None
		assert!(extract_json("no json here").is_none());
	}

	#[test]
	fn rejects_broken_json() {
		assert!(extract_json("{not json}").is_none());
	}

	#[test]
	fn the_first_of_several_objects_is_returned() {
		let v = extract_json("a {\"x\": 1} b {\"y\": 2}").expect("first object");
		assert_eq!(v, serde_json::json!({"x": 1}));
	}

	#[test]
	fn brackets_in_the_surrounding_prose_are_skipped() {
		// neither "[as requested]" nor "[end]" is JSON; the object between
		// them is complete and must be found
		let v = extract_json("Here are the items [as requested]: {\"a\": [1, 2]} [end]")
			.expect("embedded object");
		assert_eq!(v, serde_json::json!({"a": [1, 2]}));
		// an unterminated value is still nothing
		assert!(extract_json("so far {\"a\": [1, 2").is_none());
	}
}

#[cfg(test)]
mod normalize_result_tests {
	use super::normalize_result_markdown;

	#[test]
	fn strips_bom_whitespace_and_fences() {
		let raw = "\u{feff}\n```markdown\n# Title\n\nBody text with plenty of words to clear the twenty word floor easily, plus a few more for safety.\n```\n";
		let out = normalize_result_markdown(raw).expect("usable");
		assert_eq!(
			out,
			"# Title\n\nBody text with plenty of words to clear the twenty word floor easily, plus a few more for safety."
		);
	}

	#[test]
	fn drops_a_short_preamble() {
		let raw = "Here is your document:\n\n# Plan\n\nMore than twenty words of real content follow here so the check passes without any trouble at all, really and truly.";
		let out = normalize_result_markdown(raw).expect("usable");
		assert!(out.starts_with("# Plan\n"), "{out}");
	}

	#[test]
	fn synthesizes_a_title_when_missing() {
		let raw = "Shipping the redesign matters a lot this quarter. More content words to reach the required minimum count for a document.";
		let out = normalize_result_markdown(raw).expect("usable");
		assert!(
			out.starts_with("# Shipping the redesign matters a lot this quarter\n\n"),
			"{out}"
		);
		assert!(out.contains("Shipping the redesign matters a lot this quarter."));
	}

	#[test]
	fn synthesizes_a_title_from_a_fenced_body_without_one() {
		let raw = "```\nI want to organize the garage this weekend and finally sort the tools. There are boxes that have not been opened since we moved in.\n```";
		let out = normalize_result_markdown(raw).expect("usable");
		assert!(out.starts_with("# I want to organize the garage"), "{out}");
	}

	#[test]
	fn too_short_output_is_rejected() {
		assert!(normalize_result_markdown("# Tiny\n\nToo short.").is_err());
		assert!(normalize_result_markdown("").is_err());
		assert!(normalize_result_markdown("   ").is_err());
		// headings alone are not a document, however many there are
		assert!(normalize_result_markdown(
			"# A long enough title for sure\n\n## One section\n\n## Another section"
		)
		.is_err());
	}

	/// The prompts ask for short documents ("do not pad it") in the
	/// user's language: a correct short one must not be rejected for
	/// having fewer than twenty whitespace-separated words.
	#[test]
	fn a_short_but_real_document_is_usable() {
		let english =
			"# Feedback on pricing\n\n## Pricing\n\nFive dollars is too much for students.";
		assert_eq!(normalize_result_markdown(english).expect("usable"), english);
		// Chinese has no spaces between words: each sentence is one "word"
		let chinese =
			"# 今天的计划\n\n## 目标\n\n完成设计稿的第一版。\n\n## 障碍\n\n下午的会议太多。";
		assert_eq!(normalize_result_markdown(chinese).expect("usable"), chinese);
		let japanese = "# 週末の計画\n\n## やること\n\nガレージを片付けて工具を整理する。";
		assert_eq!(
			normalize_result_markdown(japanese).expect("usable"),
			japanese
		);
	}

	/// A model that hits the token cap never closes its wrapping fence;
	/// with a bare ``` opener the closing-fence search used to find the
	/// opener itself and panic on `lines[1..0]`.
	#[test]
	fn an_unclosed_fence_keeps_the_whole_document() {
		let body = "# Title\n\nBody text that simply stops when the model runs out of tokens";
		for opener in ["```", "```markdown", "```md"] {
			let out = normalize_result_markdown(&format!("{opener}\n{body}")).expect("usable");
			assert_eq!(out, body, "opener {opener}");
		}
		// only the opener, nothing else: unusable, but no panic
		assert!(normalize_result_markdown("```").is_err());
		assert!(normalize_result_markdown("```\n").is_err());
	}

	#[test]
	fn an_inner_code_block_does_not_end_an_unclosed_wrapper() {
		let raw = "```markdown\n# Title\n\nRun this first:\n\n```\nmake build\n```\n\n## After\n\nThen the rest of the document continues here";
		let out = normalize_result_markdown(raw).expect("usable");
		assert!(out.starts_with("# Title\n"), "{out}");
		assert!(
			out.ends_with("Then the rest of the document continues here"),
			"text after the inner code block was dropped: {out}"
		);
		assert!(out.contains("```\nmake build\n```"), "{out}");
	}

	#[test]
	fn a_closed_wrapper_with_an_inner_code_block_loses_only_the_wrapper() {
		let raw =
			"```markdown\n# Title\n\n```\nmake build\n```\n\nAnd some closing words after it\n```";
		let out = normalize_result_markdown(raw).expect("usable");
		assert_eq!(
			out,
			"# Title\n\n```\nmake build\n```\n\nAnd some closing words after it"
		);
	}

	/// A remark after the closed wrapper is not document, and the
	/// closing fence left in would open a code block when rendered.
	#[test]
	fn a_remark_after_a_closed_wrapper_is_dropped() {
		for body in [
			"# Plan\n\nBody text that is long enough to keep",
			"# Plan\n\n```sh\nmake build\n```\n\nAnd some closing words after it",
			"# Plan\n\n```\nmake build\n```\n\nAnd some closing words after it",
		] {
			let raw = format!("```markdown\n{body}\n```\n\nLet me know if you'd like any changes!");
			assert_eq!(normalize_result_markdown(&raw).expect("usable"), body);
		}
	}

	/// The last fence of a cut-off document can be a code block's own.
	#[test]
	fn an_unclosed_wrapper_ending_in_a_code_block_keeps_its_fence() {
		let body = "# Plan\n\nRun this command first:\n\n```sh\nmake build\n```";
		let raw = format!("```markdown\n{body}");
		assert_eq!(normalize_result_markdown(&raw).expect("usable"), body);
	}

	/// Only what reads as a preamble is dropped: an opening paragraph in
	/// front of a `##` section is the document's content.
	#[test]
	fn an_opening_paragraph_before_a_section_is_kept() {
		let raw = "I want a weekly cooking night with the neighbours in the courtyard.\n\n## Why\n\nWe barely know each other.";
		let out = normalize_result_markdown(raw).expect("usable");
		assert!(
			out.contains(
				"I want a weekly cooking night with the neighbours in the courtyard.\n\n## Why"
			),
			"{out}"
		);
		// a colon-terminated lead-in before a section is still a preamble
		let announced = "Here is the document:\n\n## Why\n\nWe barely know each other at all.";
		let out = normalize_result_markdown(announced).expect("usable");
		assert_eq!(out, "# Why\n\n## Why\n\nWe barely know each other at all.");
	}

	/// The synthesized title is plain text from the first line only.
	#[test]
	fn a_synthesized_title_carries_no_markdown_or_second_line() {
		let sections_only = "## Core idea\n\nI want a weekly cooking night in the courtyard.";
		let out = normalize_result_markdown(sections_only).expect("usable");
		assert_eq!(out, format!("# Core idea\n\n{sections_only}"));

		let list =
			"- I want **a weekly** cooking night. With everyone.\n- And a shared shopping list";
		let out = normalize_result_markdown(list).expect("usable");
		assert!(
			out.starts_with("# I want a weekly cooking night\n\n- I want"),
			"{out}"
		);

		// a first line without a sentence end stops at the line break
		let two_lines = "Cooking night in the courtyard\nEvery Thursday with all the neighbours";
		let out = normalize_result_markdown(two_lines).expect("usable");
		assert!(
			out.starts_with("# Cooking night in the courtyard\n\nCooking night"),
			"{out}"
		);

		// CJK sentence marks end the title sentence too
		let chinese = "我想每周和邻居一起做饭。这样大家可以互相认识，也能省钱。";
		let out = normalize_result_markdown(chinese).expect("usable");
		assert!(out.starts_with("# 我想每周和邻居一起做饭\n\n"), "{out}");
	}

	#[test]
	fn a_setext_title_becomes_the_title() {
		let raw = "Cooking night\n=============\n\nEvery Thursday with all the neighbours.";
		let out = normalize_result_markdown(raw).expect("usable");
		assert_eq!(
			out,
			"# Cooking night\n\nEvery Thursday with all the neighbours."
		);
	}

	#[test]
	fn a_good_document_passes_through_unchanged() {
		let good = "# Title\n\n## Section\n\nBody text with plenty of words to clear the twenty word floor easily and then some.";
		assert_eq!(normalize_result_markdown(good).expect("usable"), good);
	}
}

#[cfg(test)]
mod reply_trim_tests {
	use super::trim_after_first_question;

	#[test]
	fn a_single_question_reply_passes_through_unchanged() {
		let one = "That sounds fun.\nWhat is the first step you would take?";
		assert_eq!(trim_after_first_question(one), one);
		// trailing non-question lines after ONE question stay too
		let with_tail = "Great.\nWhat is the goal?\nTake your time.";
		assert_eq!(trim_after_first_question(with_tail), with_tail);
		// a reply with no questions at all is untouched
		let none = "Okay, noted. I will remember that.";
		assert_eq!(trim_after_first_question(none), none);
	}

	#[test]
	fn multiple_questions_are_trimmed_to_the_first() {
		let stacked = "Interesting!\nWhat happened next?\nWhy did that matter?\nAnd then?";
		assert_eq!(
			trim_after_first_question(stacked),
			"Interesting!\nWhat happened next?"
		);
		// the question mark must END its line; mid-line ones do not count
		let inline = "What? really.\nAre you sure about that plan?";
		assert_eq!(trim_after_first_question(inline), inline);
	}

	/// Replies are written in the user's language: its question marks
	/// count like the ASCII one.
	#[test]
	fn question_marks_of_other_scripts_count() {
		let chinese = "听起来很有意思。\n接下来发生了什么？\n为什么这很重要？\n然后呢？";
		assert_eq!(
			trim_after_first_question(chinese),
			"听起来很有意思。\n接下来发生了什么？"
		);
		let arabic = "هذا مثير.\nماذا حدث بعد ذلك؟\nولماذا كان ذلك مهما؟";
		assert_eq!(
			trim_after_first_question(arabic),
			"هذا مثير.\nماذا حدث بعد ذلك؟"
		);
		let greek = "Ενδιαφέρον.\nΤι έγινε μετά;\nΓιατί είχε σημασία;";
		assert_eq!(
			trim_after_first_question(greek),
			"Ενδιαφέρον.\nΤι έγινε μετά;"
		);
		// a semicolon outside Greek text is not a question
		let english = "First this;\nthen that;\nand done.";
		assert_eq!(trim_after_first_question(english), english);
	}

	#[test]
	fn a_question_closed_by_a_quote_or_emphasis_counts() {
		let stacked = "Good.\n**What happened next?**\nShe asked \"why did that matter?\"";
		assert_eq!(
			trim_after_first_question(stacked),
			"Good.\n**What happened next?**"
		);
	}
}

#[cfg(test)]
mod feedback_heading_tests {
	use super::{normalize_feedback_headings as normalize_with_title, oid_heading_texts};

	fn normalize_feedback_headings(items: &mut Vec<serde_json::Value>, sections: &[String]) {
		normalize_with_title(items, sections, Some("Title"));
	}

	fn items(json: &str) -> Vec<serde_json::Value> {
		serde_json::from_str(json).expect("valid")
	}

	#[test]
	fn heading_texts_are_the_sections_in_order() {
		let oid = "# Title\n\n## Alpha\nbody\n\n## Beta\n\n# not a section\n\n## Gamma\n";
		assert_eq!(oid_heading_texts(oid), vec!["Alpha", "Beta", "Gamma"]);
		// the sections the idea page shows, so a comment in a code block
		// is not one of them
		let fenced = "# T\n\n## Setup\n\n```sh\n# title?\n## install deps\n```\n\n## Run\n";
		assert_eq!(oid_heading_texts(fenced), vec!["Setup", "Run"]);
		assert_eq!(super::oid_title_text(fenced).as_deref(), Some("T"));
		assert_eq!(super::oid_title_text("```\n# no\n```\n"), None);
	}

	#[test]
	fn bare_and_indexed_headings_are_normalized_to_index_and_exact_text() {
		let sections = vec!["Alpha".to_string(), "Beta Plan".to_string()];
		// the model copied the text exactly (the new prompt), already
		// indexed it, or got the case wrong - all three resolve
		let mut v = items(
			r#"[{"oid_heading_text":"Beta Plan"},
			    {"oid_heading_text":"1## Alpha"},
			    {"oid_heading_text":"beta plan"}]"#,
		);
		normalize_feedback_headings(&mut v, &sections);
		assert_eq!(v[0]["oid_heading_text"], "2##Beta Plan");
		assert_eq!(v[1]["oid_heading_text"], "1##Alpha");
		// the rewrite uses the document's exact casing, not the model's
		assert_eq!(v[2]["oid_heading_text"], "2##Beta Plan");
	}

	#[test]
	fn unmatched_items_drop_unless_there_is_one_section() {
		let two = vec!["Alpha".to_string(), "Beta".to_string()];
		let mut v = items(r#"[{"oid_heading_text":"Zeta","feedback_text":"f"}]"#);
		normalize_feedback_headings(&mut v, &two);
		assert!(v.is_empty(), "no match, two sections: dropped");

		let one = vec!["The only section".to_string()];
		let mut v = items(r#"[{"oid_heading_text":"anything","feedback_text":"f"}]"#);
		normalize_feedback_headings(&mut v, &one);
		assert_eq!(v[0]["oid_heading_text"], "1##The only section");

		// an empty or missing heading on a one-section document belongs
		// to that section too
		let mut v = items(r#"[{"oid_heading_text":"","feedback_text":"f"},{"feedback_text":"g"}]"#);
		normalize_feedback_headings(&mut v, &one);
		assert_eq!(v.len(), 2);
		assert_eq!(v[0]["oid_heading_text"], "1##The only section");
		assert_eq!(v[1]["oid_heading_text"], "1##The only section");
	}

	/// The same vectors the frontend's `normalizeHeading` accepts, plus
	/// the formatting a model varies without meaning another heading.
	#[test]
	fn formatting_only_differences_still_match() {
		let sections = vec![
			"Pricing".to_string(),
			"What’s next".to_string(),
			"**Open questions**".to_string(),
		];
		let mut v = items(
			r####"[{"oid_heading_text":"### Pricing"},
			    {"oid_heading_text":"## **Pricing**"},
			    {"oid_heading_text":"Pricing:"},
			    {"oid_heading_text":"2##What's next"},
			    {"oid_heading_text":"what's   next"},
			    {"oid_heading_text":"3## Open questions"}]"####,
		);
		normalize_feedback_headings(&mut v, &sections);
		let got: Vec<&str> = v
			.iter()
			.map(|i| i["oid_heading_text"].as_str().unwrap())
			.collect();
		assert_eq!(
			got,
			[
				"1##Pricing",
				"1##Pricing",
				"1##Pricing",
				"2##What’s next",
				"2##What’s next",
				"3##**Open questions**"
			]
		);
	}

	/// The model's number is the fallback when its text matches nothing,
	/// as in the frontend's resolver; out of range it identifies nothing.
	#[test]
	fn the_number_places_an_item_whose_text_matches_nothing() {
		let sections = vec!["Alpha".to_string(), "Beta".to_string()];
		let mut v = items(
			r#"[{"oid_heading_text":"2##The second part"},
			    {"oid_heading_text":"2##"},
			    {"oid_heading_text":"3##Nowhere"},
			    {"oid_heading_text":"0##Nowhere"}]"#,
		);
		normalize_feedback_headings(&mut v, &sections);
		assert_eq!(v.len(), 2, "{v:?}");
		assert_eq!(v[0]["oid_heading_text"], "2##Beta");
		assert_eq!(v[1]["oid_heading_text"], "2##Beta");
	}

	#[test]
	fn the_number_picks_among_sections_with_the_same_heading() {
		let sections = vec![
			"Examples".to_string(),
			"Costs".to_string(),
			"Examples".to_string(),
		];
		let mut v = items(
			r#"[{"oid_heading_text":"3##Examples"},
			    {"oid_heading_text":"1##Examples"},
			    {"oid_heading_text":"Examples"},
			    {"oid_heading_text":"2##Examples"}]"#,
		);
		normalize_feedback_headings(&mut v, &sections);
		assert_eq!(v[0]["oid_heading_text"], "3##Examples");
		assert_eq!(v[1]["oid_heading_text"], "1##Examples");
		// no number, or one that points at another heading: the first
		assert_eq!(v[2]["oid_heading_text"], "1##Examples");
		assert_eq!(v[3]["oid_heading_text"], "1##Examples");
	}

	/// A document without `## ` sections: the comments are about the
	/// document itself and must survive, anchored to its title.
	#[test]
	fn a_document_without_sections_keeps_its_items_on_the_title() {
		let mut v = items(
			r#"[{"oid_heading_text":"1##Trip","feedback_text":"a"},
			    {"oid_heading_text":"General","feedback_text":"b"},
			    {"feedback_text":"c"}]"#,
		);
		normalize_with_title(&mut v, &[], Some("Trip"));
		assert_eq!(v.len(), 3);
		for item in &v {
			assert_eq!(item["oid_heading_text"], "0##Trip");
		}
		// no title either: kept exactly as produced
		let mut v = items(r#"[{"oid_heading_text":"General","feedback_text":"b"}]"#);
		normalize_with_title(&mut v, &[], None);
		assert_eq!(v[0]["oid_heading_text"], "General");
	}
}

#[cfg(test)]
mod feedback_json_tests {
	use super::extract_feedback_json;

	#[test]
	fn accepts_wellformed_feedback_documents() {
		let v = extract_feedback_json(
			r#"{"feedback_items": [{"oid_heading_text": "1## A"}]}"#,
			None,
		)
		.expect("valid");
		assert!(v["feedback_items"].is_array());
	}

	#[test]
	fn feedback_items_do_not_need_labels() {
		// the LLM no longer picks emoji labels (people react instead);
		// documents without them are valid and older ones that still
		// carry labels keep loading
		let item = r#"{"oid_heading_text": "1## A", "matched_spans": [], "feedback_text": "f", "confidence": "high", "priority": "medium", "relationships": []}"#;
		let v = extract_feedback_json(&format!(r#"{{"feedback_items": [{item}]}}"#), None)
			.expect("no labels");
		assert!(v["feedback_items"][0].get("labels").is_none());
		let legacy = r#"{"feedback_items": [{"oid_heading_text": "1## A", "labels": [{"name": "agree", "emoji": "👍"}]}]}"#;
		assert!(extract_feedback_json(legacy, None).is_some());
	}

	#[test]
	fn drops_items_without_text_and_exact_repeats() {
		// E2B added an empty-text item for every section H never mentioned
		let v = extract_feedback_json(
			r#"{"feedback_items": [
				{"oid_heading_text": "1## A", "matched_spans": [], "feedback_text": "more ideas"},
				{"oid_heading_text": "2## B", "matched_spans": [], "feedback_text": ""},
				{"oid_heading_text": "3## C", "matched_spans": [], "feedback_text": "  "},
				{"oid_heading_text": "1## A", "matched_spans": ["x"], "feedback_text": "more ideas"},
				{"oid_heading_text": "3## C", "matched_spans": [], "feedback_text": "more ideas"}
			]}"#,
			None,
		)
		.expect("valid");
		let kept: Vec<(&str, &str)> = v["feedback_items"]
			.as_array()
			.unwrap()
			.iter()
			.map(|i| {
				(
					i["oid_heading_text"].as_str().unwrap(),
					i["feedback_text"].as_str().unwrap(),
				)
			})
			.collect();
		assert_eq!(kept, [("1## A", "more ideas"), ("3## C", "more ideas")]);
	}

	/// End to end through the OID: a sectionless parent document used to
	/// lose every item.
	#[test]
	fn items_for_a_sectionless_document_are_kept() {
		let v = extract_feedback_json(
			r#"{"feedback_items": [
				{"oid_heading_text": "1##Trip", "feedback_text": "book early"},
				{"oid_heading_text": "Trip", "feedback_text": "bring a map"}
			]}"#,
			Some("# Trip\n\nOne long paragraph about the trip."),
		)
		.expect("valid");
		let items = v["feedback_items"].as_array().unwrap();
		assert_eq!(items.len(), 2);
		assert_eq!(items[0]["oid_heading_text"], "0##Trip");
	}

	/// The model may list plain values instead of objects; they are
	/// dropped whatever the parent document looks like.
	#[test]
	fn items_that_are_not_objects_are_dropped() {
		for oid in [
			"# Trip\n\nNo sections here.",
			"No title either.",
			"# Trip\n\n## Only\n\na",
			"# Trip\n\n## One\n\na\n\n## Two\n\nb",
		] {
			let v = extract_feedback_json(
				r#"{"feedback_items": [
					"I like the plan", 7, true, null, ["x"],
					{"oid_heading_text": "1## One", "feedback_text": "book early"}
				]}"#,
				Some(oid),
			)
			.expect("valid");
			let items = v["feedback_items"].as_array().unwrap();
			assert_eq!(items.len(), 1, "{oid:?}: {items:?}");
			assert_eq!(items[0]["feedback_text"], "book early");
		}
	}

	/// Brackets in the prose around the document, or a stray JSON value
	/// before it, must not cost the comment cards.
	#[test]
	fn the_feedback_document_is_found_among_other_brackets() {
		let doc = r#"{"feedback_items": [{"oid_heading_text": "1## A", "feedback_text": "f"}]}"#;
		for text in [
			format!("Here are the items [as requested]:\n{doc}"),
			format!("{doc}\n[end]"),
			format!("{{\"note\": \"draft\"}}\n{doc}"),
			format!("```json\n{doc}\n```"),
		] {
			let v = extract_feedback_json(&text, None)
				.unwrap_or_else(|| panic!("document not found in {text:?}"));
			assert_eq!(v["feedback_items"][0]["feedback_text"], "f");
		}
	}

	/// The heading is text from the idea document (possibly someone
	/// else's, possibly confidential) and the log ends up in the
	/// diagnostics report: only its length may be logged.
	#[test]
	fn an_unmatched_heading_is_logged_by_length_only() {
		let _ = log::set_logger(&CAPTURE);
		log::set_max_level(log::LevelFilter::Trace);
		let v = extract_feedback_json(
			r#"{"feedback_items": [{"oid_heading_text": "Layoffs in the Berlin team soon", "feedback_text": "f"}]}"#,
			Some("# T\n\n## Alpha\n\na\n\n## Beta\n\nb"),
		)
		.expect("valid");
		assert!(v["feedback_items"].as_array().unwrap().is_empty());
		let lines = CAPTURE.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
		assert!(
			lines
				.iter()
				.any(|l| l.contains("heading (31 chars) matches no section")),
			"the drop was not logged: {lines:?}"
		);
		assert!(
			!lines.iter().any(|l| l.contains("Berlin")),
			"heading text reached the log: {lines:?}"
		);
	}

	#[test]
	fn empty_feedback_items_is_valid() {
		assert!(extract_feedback_json(r#"{"feedback_items": []}"#, None).is_some());
	}

	/// Records every log line so a test can assert a failure was not
	/// silent. log allows one global logger per process; no other test
	/// installs one, and lines from concurrent tests are harmless here.
	struct CaptureLog(std::sync::Mutex<Vec<String>>);

	impl log::Log for CaptureLog {
		fn enabled(&self, _: &log::Metadata) -> bool {
			true
		}
		fn log(&self, record: &log::Record) {
			self.0
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.push(format!("{} {}", record.level(), record.args()));
		}
		fn flush(&self) {}
	}

	static CAPTURE: CaptureLog = CaptureLog(std::sync::Mutex::new(Vec::new()));

	#[test]
	fn unparseable_output_is_logged_not_silent() {
		let _ = log::set_logger(&CAPTURE);
		log::set_max_level(log::LevelFilter::Trace);
		// a distinctive length so the line can't come from another test
		let broken = "the model forgot the JSON entirely :(";
		let expected = format!("not valid JSON ({} chars)", broken.chars().count());
		assert!(extract_feedback_json(broken, None).is_none());
		let lines = CAPTURE.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
		assert!(
			lines
				.iter()
				.any(|l| l.starts_with("WARN") && l.contains(&expected)),
			"parse failure was not logged: {lines:?}"
		);
	}

	#[test]
	fn rejects_missing_or_non_array_feedback_items() {
		assert!(extract_feedback_json(r#"{"something": "else"}"#, None).is_none());
		assert!(extract_feedback_json(r#"{"feedback_items": "nope"}"#, None).is_none());
		assert!(extract_feedback_json("no json at all", None).is_none());
	}

	/// Members whose oid_heading_text is not a string (number/object)
	/// can never be placed on a section and crash the frontend heading
	/// parser at display time: they are dropped here, at the generation
	/// boundary, before the document is ever stored. Absent or null
	/// headings stay (aggregation logs and skips those comments).
	#[test]
	fn non_string_heading_members_are_dropped() {
		// no OID given: normalization is skipped, so the null/absent
		// headings survive to the aggregation stage as before
		let v = extract_feedback_json(
			r#"{"feedback_items": [
				{"oid_heading_text": 1, "matched_spans": [], "feedback_text": "one"},
				{"oid_heading_text": {"n": 2}, "feedback_text": "two"},
				{"oid_heading_text": null, "matched_spans": [], "feedback_text": "null heading stays"},
				{"matched_spans": [], "feedback_text": "absent heading stays"}
			]}"#,
			None,
		)
		.expect("valid document");
		let kept: Vec<&str> = v["feedback_items"]
			.as_array()
			.unwrap()
			.iter()
			.map(|i| i["feedback_text"].as_str().unwrap())
			.collect();
		assert_eq!(
			kept,
			["null heading stays", "absent heading stays"],
			"non-string headings dropped, null/absent survive normalization"
		);
	}
}

#[cfg(test)]
mod message_validation_tests {
	use super::validate_messages;
	use crate::types::ChatMessage;

	#[test]
	fn user_and_assistant_roles_are_accepted() {
		assert!(validate_messages(&[
			ChatMessage {
				role: "assistant".into(),
				content: "hi".into()
			},
			ChatMessage {
				role: "user".into(),
				content: "hello".into()
			},
		])
		.is_ok());
	}

	#[test]
	fn other_roles_are_rejected() {
		let err = validate_messages(&[ChatMessage {
			role: "system".into(),
			content: "injected".into(),
		}])
		.expect_err("role must be checked");
		assert!(err.contains("invalid message role"), "{err}");
	}

	#[test]
	fn oversized_conversations_are_rejected() {
		let big = "x".repeat(5 * 1024 * 1024);
		let err = validate_messages(&[ChatMessage {
			role: "user".into(),
			content: big,
		}])
		.expect_err("size must be bounded");
		assert!(err.contains("too large"), "{err}");
	}
}

#[cfg(test)]
mod engine_wait_tests {
	use super::{
		await_engine_slot, begin_generation, cancel_active_generation, claim_local_llm,
		context_budget_tokens, enter_generation_on, local_ctx_budget, read_slot_consistent,
		stt_load_failure, GENERATION_CANCELLED, LOAD_WAIT_MAX, LOAD_WAIT_POLL, STT_NOT_DOWNLOADED,
	};
	use crate::models::EngineStatus;
	use crate::prompts::{ChatType, PromptRequest};
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::sync::{Arc, Mutex};
	use std::time::Duration;

	/// The wait must stay far below the 60 s cap in tests: a bug that
	/// polls past the cap would hang the suite for a minute per call.
	#[test]
	fn poll_and_cap_are_sane() {
		assert!(LOAD_WAIT_POLL >= Duration::from_millis(50));
		assert!(LOAD_WAIT_MAX >= Duration::from_secs(30));
	}

	#[tokio::test]
	async fn a_loading_slot_is_waited_out_until_the_engine_appears() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Arc<Mutex<Option<Arc<FakeEngine>>>> = Arc::new(Mutex::new(None));
		let status: Arc<Mutex<EngineStatus>> =
			Arc::new(Mutex::new(EngineStatus::loading("gemma-4-E2B")));

		// the load completes 300 ms in, from another "thread"
		let filler_slot = Arc::clone(&slot);
		let filler_status = Arc::clone(&status);
		tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(300)).await;
			*filler_slot.lock().unwrap() = Some(Arc::new(FakeEngine));
			*filler_status.lock().unwrap() = EngineStatus::ready(Some("gemma-4-E2B"));
		});

		let read_slot = move || (slot.lock().unwrap().clone(), status.lock().unwrap().clone());
		let announced = Arc::new(Mutex::new(Vec::<String>::new()));
		let seen = Arc::clone(&announced);
		let on_status = move |text: &str| seen.lock().unwrap().push(text.to_string());

		let engine = await_engine_slot(
			read_slot,
			"Loading the language model...",
			Some(&on_status),
			|_| "failed".to_string(),
			"not downloaded",
			None,
			None,
		)
		.await
		.expect("the engine appears once the load lands");

		assert!(
			Arc::strong_count(&engine) >= 1,
			"the engine resolved from the filled slot"
		);
		assert_eq!(
			*announced.lock().unwrap(),
			vec!["Loading the language model...".to_string()],
			"the loading status is announced exactly once"
		);
	}

	#[tokio::test]
	async fn a_missing_slot_keeps_the_not_downloaded_message_without_waiting() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Arc<Mutex<Option<Arc<FakeEngine>>>> = Arc::new(Mutex::new(None));
		let status: Arc<Mutex<EngineStatus>> = Arc::new(Mutex::new(EngineStatus::missing()));

		let started = std::time::Instant::now();
		let read_slot = move || (slot.lock().unwrap().clone(), status.lock().unwrap().clone());
		let err = await_engine_slot(
			read_slot,
			"Loading the language model...",
			None,
			|_| "failed".to_string(),
			"Language model not downloaded yet. Open Settings > AI Models to download one.",
			None,
			None,
		)
		.await
		.expect_err("missing stays missing");
		assert_eq!(
			err,
			"Language model not downloaded yet. Open Settings > AI Models to download one."
		);
		assert!(
			started.elapsed() < Duration::from_secs(1),
			"a missing slot must not wait out the load timeout"
		);
	}

	#[tokio::test]
	async fn an_error_slot_surfaces_its_error_text() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Arc<Mutex<Option<Arc<FakeEngine>>>> = Arc::new(Mutex::new(None));
		let status: Arc<Mutex<EngineStatus>> = Arc::new(Mutex::new(EngineStatus::error(
			Some("gemma-4-E4B"),
			"bad gguf header",
		)));

		let read_slot = move || (slot.lock().unwrap().clone(), status.lock().unwrap().clone());
		let err = await_engine_slot(
			read_slot,
			"Loading the language model...",
			None,
			|status| {
				format!(
					"Language model failed to load: {}",
					status.error.clone().unwrap_or_default()
				)
			},
			"not downloaded",
			None,
			None,
		)
		.await
		.expect_err("a failed load is an error, not a wait");
		assert_eq!(err, "Language model failed to load: bad gguf header");
	}

	/// The STT error mapping, through the function production uses: an
	/// error published for something that is not a downloadable speech
	/// model (the Apple Speech notice) with no engine resident means no
	/// speech model was ever downloaded.
	#[tokio::test]
	async fn a_non_model_error_keeps_the_not_downloaded_message() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Arc<Mutex<Option<Arc<FakeEngine>>>> = Arc::new(Mutex::new(None));
		let status: Arc<Mutex<EngineStatus>> = Arc::new(Mutex::new(EngineStatus::error(
			Some("apple-speech"),
			"Apple Speech requires macOS 26+ - using whisper instead",
		)));

		let read_slot = move || (slot.lock().unwrap().clone(), status.lock().unwrap().clone());
		let err = await_engine_slot(
			read_slot,
			"Loading the speech model...",
			None,
			stt_load_failure,
			STT_NOT_DOWNLOADED,
			None,
			None,
		)
		.await
		.expect_err("no speech model resident");
		assert_eq!(err, STT_NOT_DOWNLOADED);
		assert_eq!(
			stt_load_failure(&EngineStatus::error(None, "whatever")),
			STT_NOT_DOWNLOADED
		);
	}

	/// Every downloadable speech model reports its own load failure -
	/// Parakeet as much as whisper (the old check knew only ids starting
	/// with "whisper" and sent Parakeet users to download a model they
	/// already had).
	#[test]
	fn every_catalog_speech_model_surfaces_its_load_error() {
		let ids: Vec<&str> = crate::models::STT_MODELS.iter().map(|m| m.id).collect();
		assert!(ids.iter().any(|id| id.starts_with("parakeet")), "{ids:?}");
		assert!(ids.iter().any(|id| id.starts_with("whisper")), "{ids:?}");
		for id in ids {
			assert_eq!(
				stt_load_failure(&EngineStatus::error(Some(id), "model failed to load")),
				"Speech model failed to load: model failed to load",
				"{id}"
			);
		}
	}

	/// A cancel during the wait for a loading engine ends the wait at
	/// the next poll, with the operation's own cancelled error.
	#[tokio::test]
	async fn a_cancel_ends_the_wait_for_a_loading_engine() {
		#[derive(Debug)]
		struct FakeEngine;
		let cancel = Arc::new(AtomicBool::new(false));
		let canceller = Arc::clone(&cancel);
		tokio::spawn(async move {
			tokio::time::sleep(Duration::from_millis(300)).await;
			canceller.store(true, Ordering::Relaxed);
		});
		let started = std::time::Instant::now();
		let err = await_engine_slot(
			|| {
				(
					None::<Arc<FakeEngine>>,
					EngineStatus::loading("gemma-4-E2B"),
				)
			},
			"Loading the language model...",
			None,
			|_| "failed".to_string(),
			"not downloaded",
			Some((&cancel, "generation cancelled")),
			None,
		)
		.await
		.expect_err("cancelled");
		assert_eq!(err, "generation cancelled");
		assert!(
			started.elapsed() < Duration::from_secs(5),
			"the cancel must not wait out the load: {:?}",
			started.elapsed()
		);
	}

	/// The LLM an idle unload took out is `ready` with nothing resident:
	/// the message that needs it starts the load, once, and waits.
	#[tokio::test]
	async fn an_idle_unloaded_engine_is_woken_instead_of_reported_missing() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Arc<Mutex<Option<Arc<FakeEngine>>>> = Arc::new(Mutex::new(None));
		let wakes = std::sync::atomic::AtomicUsize::new(0);
		let wake = || {
			wakes.fetch_add(1, Ordering::SeqCst);
			let done = Arc::new(AtomicBool::new(false));
			let (slot, finished) = (Arc::clone(&slot), Arc::clone(&done));
			std::thread::spawn(move || {
				std::thread::sleep(Duration::from_millis(500));
				*slot.lock().unwrap() = Some(Arc::new(FakeEngine));
				finished.store(true, Ordering::SeqCst);
			});
			done
		};
		let read_slot = || {
			(
				slot.lock().unwrap().clone(),
				EngineStatus::ready(Some("gemma-4-E2B")),
			)
		};
		await_engine_slot(
			read_slot,
			"Loading the language model...",
			None,
			|_| "failed".to_string(),
			"not downloaded",
			None,
			Some(&wake),
		)
		.await
		.expect("the engine is back");
		assert_eq!(wakes.load(Ordering::SeqCst), 1);

		// the user cancels that load: the slot is idle again, and the
		// message ends instead of waiting out the cap or loading anew
		*slot.lock().unwrap() = None;
		let cancelled = || Arc::new(AtomicBool::new(true));
		let err = await_engine_slot(
			read_slot,
			"Loading the language model...",
			None,
			|_| "failed".to_string(),
			"not downloaded",
			None,
			Some(&cancelled),
		)
		.await
		.expect_err("cancelled");
		assert_eq!(err, "model load cancelled");
	}

	/// Engine and status live behind separate locks. A load that lands
	/// between the two reads must not pair "no engine" with "ready".
	#[test]
	fn a_load_landing_between_the_reads_is_not_reported_as_missing() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Mutex<Option<Arc<FakeEngine>>> = Mutex::new(None);
		let status = Mutex::new(EngineStatus::loading("gemma-4-E2B"));
		let engine_reads = std::sync::atomic::AtomicUsize::new(0);
		let (engine, seen) = read_slot_consistent(
			|| {
				let resident = slot.lock().unwrap().clone();
				// the load completes right after the first (empty) look
				if engine_reads.fetch_add(1, Ordering::SeqCst) == 0 {
					*slot.lock().unwrap() = Some(Arc::new(FakeEngine));
					*status.lock().unwrap() = EngineStatus::ready(Some("gemma-4-E2B"));
				}
				resident
			},
			|| status.lock().unwrap().clone(),
		);
		assert!(engine.is_some(), "the installed engine was missed");
		assert_eq!(seen, EngineStatus::ready(Some("gemma-4-E2B")));
	}

	/// The mirror image: a switch that publishes Loading and vacates the
	/// slot between the reads must read as loading, not as "ready, but
	/// there is no engine".
	#[test]
	fn a_switch_starting_between_the_reads_reads_as_loading() {
		#[derive(Debug)]
		struct FakeEngine;
		let slot: Mutex<Option<Arc<FakeEngine>>> = Mutex::new(Some(Arc::new(FakeEngine)));
		let status = Mutex::new(EngineStatus::ready(Some("gemma-4-E2B")));
		let status_reads = std::sync::atomic::AtomicUsize::new(0);
		let (engine, seen) = read_slot_consistent(
			|| slot.lock().unwrap().clone(),
			|| {
				let current = status.lock().unwrap().clone();
				// the switch starts right after the first status look
				if status_reads.fetch_add(1, Ordering::SeqCst) == 0 {
					*status.lock().unwrap() = EngineStatus::loading("gemma-4-E4B");
					*slot.lock().unwrap() = None;
				}
				current
			},
		);
		assert!(engine.is_none());
		assert_eq!(seen, EngineStatus::loading("gemma-4-E4B"));
	}

	fn test_state() -> (tempfile::TempDir, crate::AppState) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("models dir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		let state = crate::AppState::new(db, dir.path().to_path_buf());
		(dir, state)
	}

	/// The generation counter is held only for an engine that is still
	/// resident: a generation waiting for a load holds nothing (or the
	/// load would wait for the generation that waits for it), and one
	/// whose engine was swapped out in between lets go again.
	#[test]
	fn the_generation_guard_is_held_only_for_the_resident_engine() {
		#[derive(Debug)]
		struct FakeEngine;
		let (_dir, state) = test_state();
		let engine = Arc::new(FakeEngine);

		let guard = enter_generation_on(&state, &engine, || Some(Arc::clone(&engine)))
			.expect("the engine is resident");
		assert_eq!(state.active_generations.load(Ordering::SeqCst), 1);
		drop(guard);
		assert_eq!(state.active_generations.load(Ordering::SeqCst), 0);

		// vacated, or replaced by another engine: no guard, counter back
		assert!(enter_generation_on(&state, &engine, || None).is_none());
		assert!(enter_generation_on(&state, &engine, || Some(Arc::new(FakeEngine))).is_none());
		assert_eq!(state.active_generations.load(Ordering::SeqCst), 0);
	}

	/// A message waiting for the model to load holds nothing the load
	/// would wait for, but quick capture must still see it.
	#[tokio::test]
	async fn a_generation_waiting_for_a_load_counts_as_pending() {
		let (_dir, state) = test_state();
		*state.llm_status.lock().unwrap() = EngineStatus::loading("gemma-4-E2B");
		let pending = || state.pending_generations.load(Ordering::SeqCst);
		{
			let (cancel, _pending) = begin_generation(&state);
			let on_status = |_: &str| {
				assert_eq!(pending(), 1, "invisible to quick capture");
				assert_eq!(state.active_generations.load(Ordering::SeqCst), 0);
				// the user gives up; the wait ends at its next poll
				cancel_active_generation(&state);
			};
			let wake = || Arc::new(AtomicBool::new(false));
			let err = claim_local_llm(&state, &cancel, &on_status, &wake)
				.await
				.err()
				.expect("cancelled");
			assert_eq!(err, GENERATION_CANCELLED);
			assert_eq!(pending(), 1, "still counted until the command answers");
		}
		assert_eq!(pending(), 0);
	}

	/// The idea-document cap follows the window the user configured (or
	/// the engine really has), not a fixed 16k.
	#[test]
	fn the_local_budget_follows_the_setting_and_the_loaded_engine() {
		use crate::llm::DEFAULT_N_CTX;
		assert_eq!(local_ctx_budget(0, None), DEFAULT_N_CTX);
		assert_eq!(local_ctx_budget(8192, None), 8192);
		assert_eq!(local_ctx_budget(65536, None), 65536);
		// a resident engine's real window wins (the setting clamped to
		// the model's trained context at load time)
		assert_eq!(local_ctx_budget(65536, Some(32768)), 32768);
		assert_eq!(local_ctx_budget(0, Some(8192)), 8192);
	}

	#[test]
	fn the_context_budget_reads_the_configured_local_window() {
		let (_dir, state) = test_state();
		let mut settings = state.ai_settings();
		assert!(!settings.uses_external_llm());
		for (requested, expected) in [(0, crate::llm::DEFAULT_N_CTX), (8192, 8192), (65536, 65536)]
		{
			settings.llm_ctx_tokens = requested;
			assert_eq!(context_budget_tokens(&state, &settings), expected);
		}
		// an 8k window caps a long idea well below the old fixed ~40 KB,
		// and a 64k window no longer cuts a 100 KB one
		let mut request = PromptRequest {
			chat_type: ChatType::Feedback,
			messages: Vec::new(),
			summarize: false,
			react_to: Some("word ".repeat(20_000)),
			react_to_author: None,
			react_to_is_current_user: false,
			structured_feedback: false,
			built_ctx: 0,
			model_is_large: false,
		};
		settings.llm_ctx_tokens = 8192;
		request.built_ctx = context_budget_tokens(&state, &settings);
		let kept = request.system_prompt().matches("word ").count() * "word ".len();
		assert!(request.idea_capped_for_ctx());
		assert!(kept > 8_000 && kept < 16_000, "{kept}");
		settings.llm_ctx_tokens = 65536;
		request.built_ctx = context_budget_tokens(&state, &settings);
		assert!(!request.idea_capped_for_ctx());
	}
}

#[cfg(test)]
mod transcription_token_tests {
	use super::{
		cancel_transcription_token, install_transcription_token, restore_transcription_token,
		take_transcription_token,
	};
	use std::sync::atomic::Ordering;

	fn test_state() -> (tempfile::TempDir, crate::AppState) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("models dir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		let state = crate::AppState::new(db, dir.path().to_path_buf());
		(dir, state)
	}

	/// The defect: the token was installed only after the capture had
	/// been converted, so a cancel pressed during the conversion set the
	/// PREVIOUS transcription's token and the new one ran to the end.
	#[test]
	fn a_cancel_right_after_stop_reaches_the_new_transcription() {
		let (_dir, state) = test_state();
		let earlier = take_transcription_token(&state);
		// stop pressed: the token is installed before any conversion work
		let (ours, previous) = install_transcription_token(&state);
		// ... the user cancels while the audio is still being converted
		cancel_transcription_token(&state);
		assert!(ours.load(Ordering::Relaxed), "the cancel missed this call");
		assert!(std::sync::Arc::ptr_eq(&previous, &earlier));
	}

	/// A stop that finds no recording hands the slot back: the
	/// transcription already running keeps its token and is not
	/// cancelled by the stray call.
	#[test]
	fn a_stop_without_a_recording_leaves_the_running_transcription_alone() {
		let (_dir, state) = test_state();
		let running = take_transcription_token(&state);
		let (ours, previous) = install_transcription_token(&state);
		restore_transcription_token(&state, &ours, previous);
		assert!(
			!running.load(Ordering::Relaxed),
			"the stray stop cancelled it"
		);
		cancel_transcription_token(&state);
		assert!(
			running.load(Ordering::Relaxed),
			"cancel no longer reaches it"
		);

		// a cancel that landed on the stray call meanwhile is passed on
		let running = take_transcription_token(&state);
		let (ours, previous) = install_transcription_token(&state);
		cancel_transcription_token(&state);
		restore_transcription_token(&state, &ours, previous);
		assert!(running.load(Ordering::Relaxed));
	}
}

#[cfg(test)]
mod transcription_retry_tests {
	use super::{
		abandon_page_work, capture_survives, discard_retained_capture, is_transient_stt_error,
		release_retained_capture, retain_capture, retained_capture, take_cancel_token,
		take_transcription_token,
	};
	use crate::models::AppState;
	use crate::stt::TRANSCRIPTION_CANCELLED;
	use std::sync::atomic::Ordering;

	fn kept() -> Option<Vec<u8>> {
		retained_capture().map(|wav| wav.to_vec())
	}

	#[test]
	fn only_a_real_failure_keeps_the_recording() {
		assert!(!capture_survives(&Ok(
			serde_json::json!({ "transcript": "hi" })
		)));
		assert!(!capture_survives(&Err(TRANSCRIPTION_CANCELLED.into())));
		assert!(capture_survives(&Err(
			"external STT error (503 Service Unavailable)".into()
		)));
		assert!(capture_survives(&Err(
			"The model is still loading - try again in a moment.".into()
		)));
	}

	#[test]
	fn the_retained_recording_survives_until_it_is_discarded() {
		// the only test touching the process-wide slot
		discard_retained_capture();
		assert!(retained_capture().is_none());
		let first = retain_capture(vec![1, 2, 3]);
		assert_eq!(kept(), Some(vec![1, 2, 3]));
		// a retry reads it without consuming it: a second failure can be
		// retried again
		assert_eq!(kept(), Some(vec![1, 2, 3]));

		// the first transcription settling late must not take the newer
		// recording with it
		let second = retain_capture(vec![4, 5]);
		release_retained_capture(&first);
		assert_eq!(kept(), Some(vec![4, 5]));
		release_retained_capture(&second);
		assert!(retained_capture().is_none());

		// a page that goes away takes its recording, its generation and
		// its transcription with it
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("models dir");
		let db = crate::db::Db::open(&dir.path().join("t.db")).expect("db");
		let state = AppState::new(db, dir.path().to_path_buf());
		let generation = take_cancel_token(&state);
		let transcription = take_transcription_token(&state);
		retain_capture(vec![6]);
		abandon_page_work(&state);
		assert!(generation.load(Ordering::Relaxed));
		assert!(transcription.load(Ordering::Relaxed));
		assert!(retained_capture().is_none());
	}

	#[test]
	fn transport_and_server_failures_are_transient() {
		assert!(is_transient_stt_error(
			"external speech endpoint request failed: connection reset"
		));
		assert!(is_transient_stt_error(
			"external STT error (503 Service Unavailable)"
		));
		assert!(is_transient_stt_error(
			"external STT error (429 Too Many Requests)"
		));
		assert!(is_transient_stt_error(
			"external STT error (408 Request Timeout)"
		));
		// would fail the same way again
		assert!(!is_transient_stt_error(
			"external STT error (401 Unauthorized)"
		));
		assert!(!is_transient_stt_error(
			"external STT error (400 Bad Request)"
		));
		assert!(!is_transient_stt_error("invalid STT response: EOF"));
		assert!(!is_transient_stt_error(TRANSCRIPTION_CANCELLED));
	}
}

#[cfg(test)]
mod regenerate_refusal_tests {
	use super::{refuse_cut_off_replacement, refuse_regenerate_with_dependents};
	use crate::db::{Db, NewIdea};
	use crate::types::IdeaType;

	fn db_with_idea(result: &str) -> (tempfile::TempDir, Db) {
		let dir = tempfile::tempdir().expect("tempdir");
		let db = Db::open(&dir.path().join("t.db")).expect("db");
		insert(&db, "idea-1", IdeaType::Original, result, None);
		(dir, db)
	}

	fn insert(db: &Db, id: &str, idea_type: IdeaType, result: &str, parent: Option<&str>) {
		db.insert_idea(NewIdea {
			id,
			title: "T",
			idea_type,
			result,
			parent_idea_id: parent,
			..Default::default()
		})
		.expect("insert idea");
	}

	/// A finished document is worth more than a fragment of a new one; an
	/// idea that has none yet takes what there is.
	#[test]
	fn a_cut_off_document_never_replaces_an_existing_one() {
		let err = refuse_cut_off_replacement(Some("# v1"), true).expect_err("cut off");
		assert!(err.contains("your current one was kept"), "{err}");
		refuse_cut_off_replacement(Some("# v1"), false).expect("a complete one replaces it");
		refuse_cut_off_replacement(None, true).expect("nothing to lose");
	}

	/// Feedback, reactions and notes are tied to the current sections:
	/// the same refusal a manual edit gets.
	#[test]
	fn dependents_block_the_regeneration() {
		let (_dir, db) = db_with_idea("# v1\n\n## A\n\nfirst");
		let idea = db.get_idea("idea-1").unwrap().unwrap();
		refuse_regenerate_with_dependents(&db, &idea).expect("nothing attached");

		// a continuation child is not feedback on this document
		insert(&db, "cont-1", IdeaType::Continuation, "# c", Some("idea-1"));
		refuse_regenerate_with_dependents(&db, &idea).expect("a continuation does not block");

		insert(&db, "fb-1", IdeaType::Feedback, "# f", Some("idea-1"));
		let err = refuse_regenerate_with_dependents(&db, &idea).expect_err("feedback blocks");
		assert!(err.contains("feedback, reactions, or notes"), "{err}");
	}

	#[test]
	fn notes_block_the_regeneration() {
		let (_dir, db) = db_with_idea("# v1\n\nfirst");
		db.add_idea_note("idea-1", "remember this").expect("note");
		let idea = db.get_idea("idea-1").unwrap().unwrap();
		assert!(refuse_regenerate_with_dependents(&db, &idea).is_err());
	}
}
