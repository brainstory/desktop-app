use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;
use tauri::ipc::Channel;
use tauri::{Emitter, Manager, State};

use crate::models::{
	download_model_file_with_pause, find_model, kv_bytes_per_token, model_url, DownloadEvent,
	ModelKind, PauseEntry,
};
use crate::types::ModelStatus;
use crate::AppState;

#[tauri::command]
pub async fn list_models(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	// async command body runs on the runtime, and the blocking work
	// (DB reads, progress-lock scans, file-existence checks for every
	// catalog entry) stays off it - and off the main thread, where a
	// sync command would run it.
	tauri::async_runtime::spawn_blocking(move || {
		let state = app.state::<AppState>();
		let settings = state.ai_settings();
		// Snapshot the progress and paused markers under the locks, then
		// release them: the loop below stats every catalog file (and can
		// scan hub-cache dirs), and holding the mutexes across that would
		// block every download event that arrives mid-scan.
		let progress: std::collections::HashMap<String, f64> = state
			.download_progress
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.map(|(id, pct)| (id.clone(), *pct))
			.collect();
		let paused: std::collections::HashMap<String, f64> = state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.filter(|(_, entry)| entry.paused)
			.map(|(id, entry)| (id.clone(), entry.pct))
			.collect();
		let total_memory = physical_memory_bytes();
		let build = |kind: ModelKind| -> Vec<ModelStatus> {
			let list: &[crate::models::ModelSpec] = match kind {
				ModelKind::Llm => &crate::models::LLM_MODELS,
				ModelKind::Stt => &crate::models::STT_MODELS,
			};
			list.iter()
				// retired models stay listed only for installs that already
				// have them (their row allows deleting/switching away)
				.filter(|spec| {
					crate::models::is_offered_for_download(spec) || state.is_model_downloaded(spec)
				})
				.map(|spec| {
					// an actively downloading model's live pct wins over
					// the marker a pause left behind
					let active_pct = progress.get(spec.id).copied();
					let paused_pct = paused.get(spec.id).copied();
					ModelStatus {
						id: spec.id.to_string(),
						label: spec.label.to_string(),
						description: spec.description.to_string(),
						kind: match kind {
							ModelKind::Llm => "llm",
							ModelKind::Stt => "stt",
						}
						.to_string(),
						size_bytes: spec.total_size_bytes(),
						downloaded: state.is_model_downloaded(spec),
						// "active" describes the engine actually running: a
						// model that is selected-but-not-downloaded must not
						// show as active (the runtime reports missing until
						// it lands)
						active: match kind {
							ModelKind::Llm => {
								!settings.uses_external_llm()
									&& settings.llm_model == spec.id
									&& state.is_model_downloaded(spec)
							}
							// A whisper model is only "active" when whisper actually
							// handles local transcription (Apple Speech mode demotes it
							// to fallback).
							ModelKind::Stt => {
								settings.stt_model == spec.id
									&& state.is_model_downloaded(spec)
									&& settings.effective_stt_engine()
										== crate::models::SpeechEngine::Whisper
							}
						},
						downloading: progress.contains_key(spec.id),
						progress: active_pct.or(paused_pct),
						paused: active_pct.is_none() && paused_pct.is_some(),
						filename: Some(spec.filename.to_string()),
						// Approximate KV-cache bytes/token powers the
						// context-window memory hint; documented catalog
						// constants for LLM rows, absent for STT rows.
						kv_bytes_per_token: match kind {
							ModelKind::Llm => Some(kv_bytes_per_token(spec) as f64),
							ModelKind::Stt => None,
						},
						memory_warning: total_memory.and_then(|total| {
							memory_warning(spec, &settings, total, |other| {
								state.is_model_downloaded(other)
							})
						}),
					}
				})
				.collect()
		};

		Ok(json!({
			"llm": build(ModelKind::Llm),
			"stt": build(ModelKind::Stt),
		}))
	})
	.await
	.map_err(|e| format!("list models task failed: {e}"))?
}

#[tauri::command]
pub async fn get_runtime_status(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	tauri::async_runtime::spawn_blocking(move || {
		let state = app.state::<AppState>();
		Ok(json!({
			"llm": state.llm_status.lock().unwrap_or_else(|e| e.into_inner()).clone(),
			"stt": state.stt_status.lock().unwrap_or_else(|e| e.into_inner()).clone(),
		}))
	})
	.await
	.map_err(|e| format!("runtime status task failed: {e}"))?
}

/// Availability and locale support of the built-in Apple Speech engine
/// (macOS 26+). Powers the engine selector and language picker in settings.
#[tauri::command]
pub async fn get_apple_stt_status() -> Result<serde_json::Value, String> {
	// the Swift bridge blocks (locale enumeration, permission state)
	tauri::async_runtime::spawn_blocking(|| {
		let status = crate::stt_apple::status();
		Ok(json!({
			"available": status.available,
			"authorized": status.authorized,
			"supportedLocales": status.supported_locales,
			"installedLocales": status.installed_locales,
		}))
	})
	.await
	.map_err(|e| format!("apple stt status task failed: {e}"))?
}

/// Physical memory of this machine in bytes; None when the system does
/// not say - the advisory built on it is then simply absent.
fn physical_memory_bytes() -> Option<u64> {
	#[cfg(unix)]
	{
		// SAFETY: sysconf takes no pointers and has no preconditions; it
		// returns -1 for a name the system does not support.
		let (pages, page_size) = unsafe {
			(
				libc::sysconf(libc::_SC_PHYS_PAGES),
				libc::sysconf(libc::_SC_PAGESIZE),
			)
		};
		(pages > 0 && page_size > 0).then(|| (pages as u64).saturating_mul(page_size as u64))
	}
	#[cfg(windows)]
	{
		/// MEMORYSTATUSEX (sysinfoapi.h)
		#[repr(C)]
		#[derive(Default)]
		struct MemoryStatusEx {
			length: u32,
			memory_load: u32,
			total_phys: u64,
			avail_phys: u64,
			total_page_file: u64,
			avail_page_file: u64,
			total_virtual: u64,
			avail_virtual: u64,
			avail_extended_virtual: u64,
		}
		#[link(name = "kernel32")]
		extern "system" {
			fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
		}
		let mut status = MemoryStatusEx {
			length: std::mem::size_of::<MemoryStatusEx>() as u32,
			..Default::default()
		};
		// SAFETY: the buffer is a live, correctly laid out MEMORYSTATUSEX
		// whose length field is set, as the call requires.
		let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
		(ok && status.total_phys > 0).then_some(status.total_phys)
	}
}

/// The share of physical memory local models may plan to occupy before
/// the row warns: two thirds, leaving the rest to the OS, the webview
/// and everything else the person has open.
const MEMORY_BUDGET_NUMERATOR: u64 = 2;
const MEMORY_BUDGET_DENOMINATOR: u64 = 3;

/// What running `spec` keeps resident, roughly: its files (the weights
/// are mapped whole), for an LLM the KV cache of the configured context
/// window, plus the selected model of the OTHER kind when that one is
/// downloaded - the speech model and the LLM are loaded side by side.
fn estimated_memory_bytes(
	spec: &crate::models::ModelSpec,
	settings: &crate::models::AiSettings,
	downloaded: impl Fn(&crate::models::ModelSpec) -> bool,
) -> u64 {
	let window = |tokens: u32| -> u64 {
		if tokens == 0 {
			crate::llm::DEFAULT_N_CTX as u64
		} else {
			tokens as u64
		}
	};
	let own = match spec.kind {
		ModelKind::Llm => spec.total_size_bytes().saturating_add(
			kv_bytes_per_token(spec).saturating_mul(window(settings.llm_ctx_tokens)),
		),
		ModelKind::Stt => spec.total_size_bytes(),
	};
	let companion = match spec.kind {
		ModelKind::Llm => (!settings.uses_external_stt())
			.then(|| find_model(&settings.stt_model, ModelKind::Stt))
			.flatten(),
		ModelKind::Stt => (!settings.uses_external_llm())
			.then(|| find_model(&settings.llm_model, ModelKind::Llm))
			.flatten(),
	}
	.filter(|other| downloaded(other))
	.map(|other| match other.kind {
		ModelKind::Llm => other.total_size_bytes().saturating_add(
			kv_bytes_per_token(other).saturating_mul(window(settings.llm_ctx_tokens)),
		),
		ModelKind::Stt => other.total_size_bytes(),
	})
	.unwrap_or(0);
	own.saturating_add(companion)
}

/// A one-line advisory when `spec` is likely too large for a machine
/// with `total_memory` bytes of RAM, None when it fits. Nothing in the
/// model flow refuses on memory - the person may know better (swap, a
/// machine about to be upgraded) - but downloading and activating a
/// 5 GB model on an 8 GB laptop without a word ends in heavy swapping
/// or the app being killed, with nothing saying why.
fn memory_warning(
	spec: &crate::models::ModelSpec,
	settings: &crate::models::AiSettings,
	total_memory: u64,
	downloaded: impl Fn(&crate::models::ModelSpec) -> bool,
) -> Option<String> {
	let needed = estimated_memory_bytes(spec, settings, downloaded);
	let budget = total_memory / MEMORY_BUDGET_DENOMINATOR * MEMORY_BUDGET_NUMERATOR;
	if needed <= budget {
		return None;
	}
	let gb = |bytes: u64| bytes as f64 / (1024.0 * 1024.0 * 1024.0);
	Some(format!(
		"Needs about {:.1} GB of memory with the other selected model; this computer has {:.0} GB, so it may run slowly or fail to load",
		gb(needed),
		gb(total_memory)
	))
}

/// Removes the download's bookkeeping entries when dropped, so even a
/// panicking task can't wedge future downloads with a stale entry.
struct DownloadGuard {
	app: tauri::AppHandle,
	model_id: String,
}

/// Bytes-per-second and ETA from consecutive progress reports. Progress
/// arrives a few times a second while bytes flow, so each delta is a
/// meaningful sample; the rate is lightly smoothed so the label does not
/// flicker, and the ETA derives from the smoothed rate. A resumed
/// transfer reports its position before AND after re-hashing the staged
/// prefix; the repeat moves the baseline to where bytes start to flow.
struct ProgressRate {
	total: u64,
	last: Option<(std::time::Instant, u64)>,
	smoothed: Option<f64>,
}

/// The shortest interval that may seed the smoothed rate: the first
/// chunk of a resumed transfer lands right after its baseline, and one
/// chunk over a few microseconds is no speed.
const MIN_FIRST_RATE_SAMPLE_SECS: f64 = 0.1;

impl ProgressRate {
	fn new(total: u64) -> Self {
		Self {
			total,
			last: None,
			smoothed: None,
		}
	}

	/// Feed a progress percentage; None when there is nothing new to say
	/// (unknown size, the first report, or a non-advancing sample).
	fn update(&mut self, pct: f64) -> Option<(f64, u64)> {
		if self.total == 0 || pct < 0.0 {
			return None;
		}
		let bytes = ((pct / 100.0) * self.total as f64).round() as u64;
		self.update_at(bytes, std::time::Instant::now())
	}

	/// [`Self::update`] with an injected clock, so the arithmetic is
	/// testable without sleeping.
	fn update_at(&mut self, bytes: u64, now: std::time::Instant) -> Option<(f64, u64)> {
		let (previous_at, previous_bytes) = match self.last {
			// the first report is the baseline, nothing to measure yet
			None => {
				self.last = Some((now, bytes));
				return None;
			}
			Some(previous) => previous,
		};
		let elapsed = now.duration_since(previous_at).as_secs_f64();
		let advanced = bytes.saturating_sub(previous_bytes) as f64;
		if self.smoothed.is_none() {
			if advanced <= 0.0 {
				// nothing has flowed yet: the wait so far (hashing the
				// staged prefix) is not transfer time
				self.last = Some((now, bytes));
				return None;
			}
			if elapsed < MIN_FIRST_RATE_SAMPLE_SECS {
				return None;
			}
		}
		// a non-advancing sample keeps the old baseline, so the next
		// advancing report still spans the original interval
		if elapsed <= 0.0 || advanced <= 0.0 {
			return None;
		}
		self.last = Some((now, bytes));
		let sample = advanced / elapsed;
		let rate = match self.smoothed {
			Some(previous_rate) => previous_rate * 0.7 + sample * 0.3,
			None => sample,
		};
		self.smoothed = Some(rate);
		let remaining = self.total.saturating_sub(bytes) as f64;
		let eta = (remaining / rate).ceil();
		if !eta.is_finite() || eta < 0.0 || eta > u64::MAX as f64 {
			return None;
		}
		Some((rate, eta as u64))
	}
}

impl Drop for DownloadGuard {
	fn drop(&mut self) {
		if let Some(state) = self.app.try_state::<AppState>() {
			unregister_download(&state, &self.model_id);
		}
	}
}

/// Insert a download into the bookkeeping maps under one critical
/// section, so a concurrent `cancel_download`/`pause_download` or
/// `download_model` can never observe a half-registered download. Err
/// means this model is already downloading. Returns the fresh cancel and
/// pause tokens.
fn register_download(
	state: &AppState,
	model_id: &str,
) -> Result<(Arc<AtomicBool>, Arc<AtomicBool>), String> {
	// Lock ordering (progress, then cancels, then pauses) must match
	// unregister_download.
	let mut progress = state
		.download_progress
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let mut cancels = state
		.download_cancels
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let mut pauses = state
		.download_pauses
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	// a cancel entry without progress is a finished download whose
	// auto-load still holds the slot
	if progress.contains_key(model_id) || cancels.contains_key(model_id) {
		return Err("model is already downloading".into());
	}
	let cancel = Arc::new(AtomicBool::new(false));
	let pause = Arc::new(AtomicBool::new(false));
	progress.insert(model_id.to_string(), 0.0);
	cancels.insert(model_id.to_string(), cancel.clone());
	// a fresh attempt supersedes a paused one: Resume restarts the
	// transfer from the kept `.part` under a new control
	pauses.insert(
		model_id.to_string(),
		PauseEntry {
			token: pause.clone(),
			pct: 0.0,
			paused: false,
		},
	);
	Ok((cancel, pause))
}

/// The transfer finished: stop reporting the model as downloading, but
/// keep its cancel entry (which still holds the slot) until the
/// DownloadGuard drops after the auto-load. A paused marker cannot
/// survive a completed download either.
fn finish_download_progress(state: &AppState, model_id: &str) {
	state
		.download_progress
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(model_id);
	state
		.download_pauses
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(model_id);
}

/// Remove a download's bookkeeping entries (inverse of register_download).
/// A *paused* entry is kept on purpose: Resume needs its recorded
/// progress, and it is cleared by the next registration, a cancel, a
/// finished download or a model delete.
fn unregister_download(state: &AppState, model_id: &str) {
	state
		.download_progress
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(model_id);
	state
		.download_cancels
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(model_id);
	let mut pauses = state
		.download_pauses
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let paused = pauses
		.get(model_id)
		.map(|entry| entry.paused)
		.unwrap_or(false);
	if !paused {
		pauses.remove(model_id);
	}
}

/// Cancel the in-flight model load (the load's progress callback
/// aborts), or the one startup announced and has not begun. A cancel belongs to the load it was pressed for: with no
/// load holding the LLM slot there is nothing to cancel, and the
/// request is dropped instead of being left behind as a flag that
/// would abort the NEXT, unrelated load the moment it starts.
#[tauri::command]
pub fn cancel_model_load(app: tauri::AppHandle) -> Result<(), String> {
	use tauri::Manager;
	request_llm_load_cancel(&app.state::<AppState>(), &crate::AppStatusEvents(&app));
	Ok(())
}

/// Set the LLM load's cancel flag when a load (or anything else that
/// claimed the slot) is in flight, or call off the load startup still
/// has ahead of it; returns whether there was anything to cancel. A flag
/// set while the claim belongs to something that does not consume it
/// (the rollback after a cancelled switch, a delete) is cleared by the
/// next load when it claims the slot.
fn request_llm_load_cancel(state: &AppState, events: &dyn crate::StatusEvents) -> bool {
	if state.cancel_announced_llm_load(events) {
		return true;
	}
	if !state.llm_loading.load(Ordering::SeqCst) {
		return false;
	}
	state.llm_load_cancel.store(true, Ordering::Relaxed);
	true
}

/// Everything the download pre-flight resolved, produced in one pass on
/// the blocking pool: the pending-file list (hub-cache scans and stats),
/// the created cache directory, the free-space verdict and the single
/// settings read both the endpoint and the token come from.
struct DownloadPreflight {
	spec: crate::models::ModelSpec,
	pending: Vec<crate::models::ModelSpec>,
	pending_bytes: u64,
	cache: std::path::PathBuf,
	hf_endpoint: String,
	hf_token: String,
}

#[tauri::command]
pub async fn download_model(
	app: tauri::AppHandle,
	state: State<'_, AppState>,
	model_id: String,
	on_event: Channel<DownloadEvent>,
) -> Result<(), String> {
	// The pre-flight stats the hub cache, creates directories, checks
	// free space and reads the settings (keychain + DB when cold) - all
	// blocking work that must not run on the async worker (or, before
	// this command was async, on the main thread).
	let app_for_preflight = app.clone();
	let model_id_for_preflight = model_id.clone();
	let preflight =
		tauri::async_runtime::spawn_blocking(move || -> Result<DownloadPreflight, String> {
			let state = app_for_preflight.state::<AppState>();
			let model_id = model_id_for_preflight;
			let spec = find_model(&model_id, ModelKind::Llm)
				.or_else(|| find_model(&model_id, ModelKind::Stt))
				.ok_or_else(|| format!("unknown model {model_id}"))?
				.clone();

			// Already present (app copy or hub cache)? Nothing to
			// download - the UI hides the button, this covers races and
			// stale cards. A hub-cache file whose size disagrees with the
			// pinned spec is NOT "already downloaded": a truncated or
			// foreign copy must be re-downloadable.
			// Every file of the model (the main file, plus the companions
			// of a multi-file ONNX model) that is not already present. A
			// file counts as present when it is the app copy or a
			// hub-cache file of the pinned size; a truncated or foreign
			// copy must be re-downloadable.
			let present = |file: &crate::models::ModelSpec| {
				let existing = state.resolve_model_file(file);
				let size_matches = existing.as_ref().is_some_and(|path| {
					std::fs::metadata(path)
						.map(|m| m.len() == file.size_bytes)
						.unwrap_or(false)
				});
				existing.is_some() && (existing == Some(state.model_path(file)) || size_matches)
			};
			let pending: Vec<crate::models::ModelSpec> = spec
				.all_file_specs()
				.into_iter()
				.filter(|file| !present(file))
				.collect();
			if pending.is_empty() {
				return Err("model is already downloaded".into());
			}
			let pending_bytes: u64 = pending.iter().map(|f| f.size_bytes).sum();

			// Downloads land directly in the hub cache as
			// content-addressed blobs (blobs/<pinned sha256>), the same
			// layout other HF tooling uses, so one copy serves everyone
			// and nothing migrates later.
			let cache = crate::models::primary_hub_cache();
			let dest = crate::models::hf_blob_path(&cache, &spec);
			// All fallible setup happens BEFORE the bookkeeping is
			// registered: a failure here must not leave the model
			// reported as "downloading" forever (which would block
			// re-download and delete until restart).
			std::fs::create_dir_all(dest.parent().ok_or("blob path has no parent")?)
				.map_err(|e| e.to_string())?;

			// Pre-flight free space: a staged `.part` that can grow past
			// the volume's limit fails late (ENOSPC mid-transfer). Refuse
			// up front when even the model plus a 64 MiB scratch margin
			// does not fit, crediting what an earlier attempt already
			// left on disk (a `.part` prefix, or a finished blob that
			// only lacks its snapshot entry).
			let already_on_disk: u64 = pending
				.iter()
				.map(|file| crate::models::download_bytes_on_disk(&cache, file))
				.sum();
			let needed = pending_bytes
				.saturating_sub(already_on_disk)
				.saturating_add(64 * 1024 * 1024);
			let available = fs4::available_space(&cache).map_err(|e| e.to_string())?;
			if available < needed {
				let short_by_mb = (needed - available) / (1024 * 1024);
				return Err(format!(
					"not enough disk space: this model needs about {} MB more - free some room and try again",
					short_by_mb.max(1)
				));
			}

			// one settings read feeds both the endpoint and the token
			let settings = state.ai_settings();
			Ok(DownloadPreflight {
				spec,
				pending,
				pending_bytes,
				cache,
				hf_endpoint: crate::models::hf_endpoint(&settings),
				hf_token: settings.hf_token,
			})
		})
		.await
		.map_err(|e| format!("download pre-flight task failed: {e}"))??;

	let DownloadPreflight {
		spec,
		pending,
		pending_bytes,
		cache,
		hf_endpoint,
		hf_token,
	} = preflight;
	// Every download event carries the label, so UI surfaces outside the
	// settings page (the sidebar progress pill, the chat setup notice)
	// can name the model without fetching the catalog.
	let spec_label = spec.label.to_string();

	// re-vet the resolved endpoint (setting, mirror or HF_ENDPOINT env)
	// before a byte moves or the token is attached
	crate::models::validate_endpoint_url(&hf_endpoint).map_err(|e| {
		format!(
			"invalid HuggingFace download endpoint (Settings, AI Models, mirror - or HF_ENDPOINT): {e}"
		)
	})?;

	// This download gets its own cancel and pause tokens, fully
	// independent of the generation token - chatting must never kill a
	// download and vice versa.
	let (cancel, pause) = register_download(&state, &model_id)?;
	// The guard exists before the spawn, so nothing between registration
	// and the spawned task can leak the bookkeeping entries.
	let guard = DownloadGuard {
		app: app.clone(),
		model_id: model_id.clone(),
	};

	let app_handle = app.clone();

	tauri::async_runtime::spawn(async move {
		let _guard = guard;
		{
			let state = app_handle.state::<AppState>();
			let model_id = model_id.clone();
			// Speed/ETA come from consecutive progress reports: bytes
			// derive from pct × the catalog size, the delta between
			// reports gives the rate (lightly smoothed so the label does
			// not flicker).
			let mut rate = ProgressRate::new(pending_bytes);
			let mut on_progress = |pct: f64| {
				state
					.download_progress
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.insert(model_id.clone(), pct);
				let (bytes_per_sec, eta_secs) = match rate.update(pct) {
					Some((bytes_per_sec, eta_secs)) => (Some(bytes_per_sec), Some(eta_secs)),
					None => (None, None),
				};
				let _ = on_event.send(DownloadEvent::Progress {
					model_id: None,
					label: None,
					pct,
					bytes_per_sec,
					eta_secs,
				});
				let _ = app_handle.emit(
					"model-download",
					DownloadEvent::Progress {
						model_id: Some(model_id.clone()),
						label: Some(spec_label.clone()),
						pct,
						bytes_per_sec,
						eta_secs,
					},
				);
			};
			// The pending files one after another (companions are small;
			// the main file dominates), progress reported over their
			// combined size. A pause or cancel stops at the current file;
			// a resume skips the files that already landed.
			let mut result: Result<(), String> = Ok(());
			let mut done_bytes: u64 = 0;
			for file in &pending {
				let url = model_url(file, &hf_endpoint);
				let file_dest = crate::models::hf_blob_path(&cache, file);
				let base = done_bytes;
				let mut on_file_progress = |pct: f64| {
					let bytes = base as f64 + (pct / 100.0) * file.size_bytes as f64;
					on_progress((bytes / pending_bytes.max(1) as f64 * 100.0).min(100.0));
				};
				result = download_model_file_with_pause(
					&url,
					&file_dest,
					file.size_bytes,
					file.sha256,
					&hf_token,
					&cancel,
					&pause,
					&mut on_file_progress,
				)
				.await;
				if result.is_err() {
					break;
				}
				// publish the blob under snapshots/<main sha>/<file> so
				// discovery (ours and other HF tools) sees it, every file
				// of the model in one folder. A publish failure means the
				// model is NOT resolvable (resolve_model_file reads
				// snapshots), so it must be reported as a failure instead
				// of "done": the UI would otherwise show a downloaded
				// model the app cannot load.
				// (links, and on a filesystem without them a multi-GB
				// copy: blocking work, kept off the async worker)
				let published = {
					let cache = cache.clone();
					let file = file.clone();
					let snapshot = spec.sha256;
					tauri::async_runtime::spawn_blocking(move || {
						crate::models::materialize_snapshot_in(&cache, &file, snapshot)
					})
					.await
					.unwrap_or_else(|e| Err(format!("publish task failed: {e}")))
				};
				if let Err(e) = published {
					log::error!(
						"could not create the cache snapshot for {} ({}): {e}",
						spec.id,
						file.filename
					);
					result = Err(format!(
						"the model file was downloaded but could not be published to the cache: {e}"
					));
					break;
				}
				done_bytes += file.size_bytes;
			}

			match result {
				Ok(()) => {
					let _ = on_event.send(DownloadEvent::Done {
						model_id: None,
						label: None,
					});
					let _ = app_handle.emit(
						"model-download",
						DownloadEvent::Done {
							model_id: Some(model_id.clone()),
							label: Some(spec_label.clone()),
						},
					);
					// The download itself is finished: the model stops
					// reporting "downloading" while its engine spins up,
					// but the guard (and its cancel entry) lives until the
					// auto-load below is done, so delete_model can't slip
					// in and remove the file the load is about to open.
					finish_download_progress(&app_handle.state::<AppState>(), &model_id);
					// Load the model now when the loader's plan calls for
					// it - or, when nothing local is set up for this kind
					// yet, after activating it first (see DownloadPlan).
					// The plan stats every catalog file and the activation
					// writes the settings row (database, keychain probes):
					// blocking work, kept off the async worker.
					let (load_generation, activated) = {
						let app = app_handle.clone();
						let spec = spec.clone();
						tauri::async_runtime::spawn_blocking(move || {
							let state = app.state::<AppState>();
							match download_plan(&state, &spec, crate::apple::speech_available()) {
								DownloadPlan::LoadSelected(generation) => (Some(generation), false),
								DownloadPlan::ActivateThenLoad => {
									match state.mutate_ai_settings(|s| {
										apply_activation(s, &spec);
										Ok(())
									}) {
										Ok((_settings, generation)) => (Some(generation), true),
										Err(e) => {
											log::error!(
												"could not activate the downloaded model {}: {e}",
												spec.id
											);
											(None, false)
										}
									}
								}
								DownloadPlan::Nothing => (None, false),
							}
						})
						.await
						.unwrap_or_else(|e| {
							log::error!("post-download plan task failed: {e}");
							(None, false)
						})
					};
					if activated {
						// the models list's "Active" badge must move without
						// waiting for another event
						let _ = app_handle.emit(
							"model-download",
							DownloadEvent::Activated {
								model_id: model_id.clone(),
								label: spec_label.clone(),
							},
						);
					}
					if let Some(generation) = load_generation {
						// A load failure must not read as a successful
						// activation (the runtime-status event fires from
						// inside the loader too); report it on the same
						// channel/event the download UI already listens to.
						let app2 = app_handle.clone();
						let spec_id = spec.id;
						let load_result = tauri::async_runtime::spawn_blocking(move || {
							let state = app2.state::<AppState>();
							let events = crate::AppStatusEvents(&app2);
							match spec.kind {
								ModelKind::Llm => state.load_llm_events(&events, &spec, generation),
								ModelKind::Stt => {
									let loaded = state.load_stt_events(&events, &spec, generation);
									// The load path reports the local model itself
									// (ready, or its error). When something else
									// transcribes - Apple Speech in auto mode, with
									// this model only its fallback - the loader's
									// own reconciliation puts that status back,
									// exactly as it does at startup.
									let decided_elsewhere = crate::plan_model_load(
										&state.ai_settings(),
										crate::apple::speech_available(),
										|candidate| state.is_model_downloaded(candidate),
									)
									.stt_status
									.is_some();
									if decided_elsewhere {
										crate::models::loader::reconcile_slot_to_current(
											&state,
											&events,
											ModelKind::Stt,
										);
									}
									loaded
								}
							}
						})
						.await
						.unwrap_or_else(|e| Err(format!("load task failed: {e}")));
						if let Err(e) = load_result {
							log::error!("auto-load of {spec_id} failed: {e}");
							let _ = on_event.send(DownloadEvent::LoadError {
								model_id: None,
								label: None,
								message: e.clone(),
							});
							let _ = app_handle.emit(
								"model-download",
								DownloadEvent::LoadError {
									model_id: Some(model_id.clone()),
									label: Some(spec_label.clone()),
									message: e,
								},
							);
						}
					}
				}
				Err(e) => {
					// A user cancel and a user pause are not failures:
					// each gets its own kind (no red "download failed" for
					// a button the user pressed). A cancel discards the
					// staged prefix; a pause keeps it and records where the
					// transfer stopped so Resume continues from there.
					let is_cancelled = e == crate::models::DOWNLOAD_CANCELLED;
					let is_paused = e == crate::models::DOWNLOAD_PAUSED;
					let state = app_handle.state::<AppState>();
					if is_cancelled {
						// a cancel discards the staged prefix: no paused
						// state may linger for a retry to resume from
						state
							.download_pauses
							.lock()
							.unwrap_or_else(|e| e.into_inner())
							.remove(&model_id);
						// A multi-file model publishes each file as it lands,
						// so a cancel during a later file would leave the
						// finished ones (Parakeet's 652 MB encoder) on disk
						// behind a row that shows neither Delete nor
						// Discard. Take them back: a cancel frees the space.
						if !spec.companions.is_empty() {
							let cache = cache.clone();
							let spec = spec.clone();
							let cleanup = tauri::async_runtime::spawn_blocking(move || {
								discard_published_files(&cache, &spec)
							})
							.await;
							if let Err(e) = cleanup {
								log::warn!("cancel cleanup task failed: {e}");
							}
						}
						let _ = on_event.send(DownloadEvent::Cancelled {
							model_id: None,
							label: None,
						});
						let _ = app_handle.emit(
							"model-download",
							DownloadEvent::Cancelled {
								model_id: Some(model_id.clone()),
								label: Some(spec_label.clone()),
							},
						);
					} else if is_paused {
						// record where the transfer stopped; unregister
						// keeps paused entries, so Resume (and a fresh page
						// load) can show the progress
						let pct = state
							.download_progress
							.lock()
							.unwrap_or_else(|e| e.into_inner())
							.get(&model_id)
							.copied()
							.unwrap_or(0.0);
						let mut pauses = state
							.download_pauses
							.lock()
							.unwrap_or_else(|e| e.into_inner());
						if let Some(entry) = pauses.get_mut(&model_id) {
							entry.pct = pct;
							entry.paused = true;
						}
						drop(pauses);
						let _ = on_event.send(DownloadEvent::Paused {
							model_id: None,
							label: None,
							pct,
						});
						let _ = app_handle.emit(
							"model-download",
							DownloadEvent::Paused {
								model_id: Some(model_id.clone()),
								label: Some(spec_label.clone()),
								pct,
							},
						);
					} else {
						let _ = on_event.send(DownloadEvent::Error {
							model_id: None,
							label: None,
							message: e.clone(),
						});
						let _ = app_handle.emit(
							"model-download",
							DownloadEvent::Error {
								model_id: Some(model_id.clone()),
								label: Some(spec_label.clone()),
								message: e,
							},
						);
					}
				}
			}
		}
	});

	Ok(())
}

/// Take back the files a cancelled multi-file download already
/// published: each file's entry under `snapshots/<main sha256>/` (a
/// folder only this app writes - other tools name theirs after a
/// commit), the folder once empty, any staged remainder, and the blob
/// unless a snapshot of another tool still carries that file. Best
/// effort: a failure is logged and the rest still goes.
fn discard_published_files(cache: &std::path::Path, spec: &crate::models::ModelSpec) {
	for file in spec.all_file_specs() {
		let blob = crate::models::hf_blob_path(cache, &file);
		let Some(repo_dir) = blob.parent().and_then(std::path::Path::parent) else {
			continue;
		};
		let snapshot_dir = repo_dir.join("snapshots").join(spec.sha256);
		let entry = snapshot_dir.join(file.filename);
		if entry.symlink_metadata().is_ok() {
			if let Err(e) = std::fs::remove_file(&entry) {
				log::warn!("could not remove {}: {e}", entry.display());
				continue;
			}
		}
		// only succeeds once the folder is empty, which is the point
		let _ = std::fs::remove_dir(&snapshot_dir);
		if let Err(e) = crate::models::remove_staged_part(&blob) {
			log::warn!("could not remove the staged part of {}: {e}", file.filename);
		}
		// Still resolvable without this app's entry: another tool
		// fetched the same file into its own snapshot. Its link and the
		// blob behind it are not this download's to remove.
		if crate::models::hf_cache_model_path(cache, &file).is_some() {
			continue;
		}
		// nothing publishes the file any more: prune its blob (kept
		// when a snapshot still links to it under another name)
		if let Err(e) = crate::models::remove_cached_model(cache, &file, &Default::default()) {
			log::warn!("could not remove the cached {}: {e}", file.filename);
		}
	}
}

/// How long a delete waits for an in-flight load of the model's engine
/// kind before reporting busy (a load that long is wedged).
const DELETE_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Delete `spec`'s files: the legacy app-dir copy first, then every
/// hub-cache candidate (snapshot links, and the blob only when no
/// other snapshot in that repo still references it - huggingface's
/// own pruning rule; anything unverifiable is retained). Returns
/// whether anything was removed. `verified` carries the snapshot-file
/// hashes taken before the engine-slot claim.
fn delete_model_files(
	state: &AppState,
	spec: &crate::models::ModelSpec,
	caches: &[std::path::PathBuf],
	verified: &crate::models::VerifiedSnapshotFiles,
) -> Result<bool, String> {
	let mut deleted = false;
	let app_path = state.model_path(spec);
	// a paused or interrupted transfer's staging file goes with the model
	if crate::models::remove_staged_part(&app_path)? {
		deleted = true;
	}
	if app_path.is_file() {
		std::fs::remove_file(&app_path).map_err(|e| e.to_string())?;
		deleted = true;
	}
	for cache in caches {
		if crate::models::remove_staged_part(&crate::models::hf_blob_path(cache, spec))? {
			deleted = true;
		}
		deleted |= crate::models::remove_cached_model(cache, spec, verified)?;
	}
	Ok(deleted)
}

/// The exclusive delete for `spec` against the real runtime slots,
/// over an injectable event sink and hub-cache list (tests point the
/// caches at temp dirs; production passes every candidate).
/// `discarding_pause` is set when the delete is the Discard of a paused
/// download: there may be nothing on disk at all (a pause that landed
/// before the first byte), and dropping the pause is then the whole
/// job, not a "model file not found" failure.
fn delete_model_events(
	state: &AppState,
	events: &dyn crate::StatusEvents,
	spec: &crate::models::ModelSpec,
	caches: &[std::path::PathBuf],
	slot_wait: std::time::Duration,
	discarding_pause: bool,
) -> Result<(), String> {
	// Hash verification of snapshot files runs BEFORE the engine-slot
	// claim: the delete can wait a long time for an in-flight model load,
	// and hashing multi-GB files while holding that claim would extend
	// the window in which every other engine operation is blocked.
	// every file of the model: the main file and, for a multi-file
	// (ONNX) model, its companions
	let files = spec.all_file_specs();
	let verified: Vec<crate::models::VerifiedSnapshotFiles> = files
		.iter()
		.map(|file| crate::models::verified_snapshot_files(caches, file))
		.collect();
	let delete_files = || {
		let mut deleted = discarding_pause;
		for (file, verified) in files.iter().zip(&verified) {
			deleted |= delete_model_files(state, file, caches, verified)?;
		}
		if spec.companions.is_empty() {
			return Ok(deleted);
		}
		// the link folder a multi-file model may have been loaded from
		// (see AppState::model_dir_for) holds only links: drop it
		let link_dir = state.models_dir().join(spec.id);
		if link_dir.is_dir() {
			std::fs::remove_dir_all(&link_dir).map_err(|e| e.to_string())?;
		}
		Ok(deleted)
	};
	// Download bookkeeping only - a load of the engine kind is NOT part
	// of the guard: the delete runs under the engine slot claim, which
	// waits out or times out on loads.
	let blocked = || state.delete_blocked_by_download(spec);
	state.delete_model_kind_events(events, spec, &blocked, &delete_files, slot_wait)
}

/// Delete `spec` and, with it, the marker of a paused download of it.
/// Returns whether such a paused download was discarded, so the caller
/// can tell the UI (which keeps its own "paused" entry until an event
/// clears it).
///
/// The marker is removed only AFTER the delete went through: a delete
/// that is refused because the model is downloading again (Resume
/// followed at once by Discard) must leave the pause control of that
/// running download intact.
fn delete_model_and_pause_marker(
	state: &AppState,
	events: &dyn crate::StatusEvents,
	spec: &crate::models::ModelSpec,
	caches: &[std::path::PathBuf],
	slot_wait: std::time::Duration,
) -> Result<bool, String> {
	let is_paused = || {
		state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get(spec.id)
			.is_some_and(|entry| entry.paused)
	};
	delete_model_events(state, events, spec, caches, slot_wait, is_paused())?;
	// The delete held the engine slot with no download registered, so
	// an entry still marked paused is the one this delete discards; a
	// download that registered since replaced it with a live entry.
	let mut pauses = state
		.download_pauses
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let discarded = pauses.get(spec.id).is_some_and(|entry| entry.paused);
	if discarded {
		pauses.remove(spec.id);
	}
	Ok(discarded)
}

#[tauri::command]
pub async fn delete_model(app: tauri::AppHandle, model_id: String) -> Result<(), String> {
	// Dropping the mmapped engine and removing a multi-GB file can stall
	// for seconds; never do that on the main thread (a sync command).
	tauri::async_runtime::spawn_blocking(move || {
		let state = app.state::<AppState>();
		let spec = find_model(&model_id, ModelKind::Llm)
			.or_else(|| find_model(&model_id, ModelKind::Stt))
			.ok_or_else(|| format!("unknown model {model_id}"))?;
		let events = crate::AppStatusEvents(&app);
		let caches = crate::models::hf_hub_cache_candidates();
		let discarded_pause =
			delete_model_and_pause_marker(&state, &events, spec, &caches, DELETE_SLOT_WAIT)?;
		if discarded_pause {
			// Discard of a paused download: the download store drops its
			// "paused" entry only on an event, and without one the row
			// kept offering Resume for a transfer that no longer exists.
			let _ = app.emit(
				"model-download",
				DownloadEvent::Cancelled {
					model_id: Some(spec.id.to_string()),
					label: Some(spec.label.to_string()),
				},
			);
		}
		Ok(())
	})
	.await
	.map_err(|e| format!("delete task failed: {e}"))?
}

/// Cancel an in-flight download. The token is checked between chunks, so
/// the transfer stops within a second or two and the `.part` file is
/// removed by the downloader's normal failure path.
#[tauri::command]
pub fn cancel_download(state: State<'_, AppState>, model_id: String) -> Result<(), String> {
	let token = state
		.download_cancels
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&model_id)
		.cloned();
	match token {
		Some(token) => {
			token.store(true, Ordering::Relaxed);
			Ok(())
		}
		None => Err(format!("no download in progress for {model_id}")),
	}
}

/// Pause an in-flight download: the transfer stops within a tick and
/// KEEPS its staged `.part`, and the UI is told to offer Resume (a fresh
/// `download_model` continues from the prefix).
#[tauri::command]
pub fn pause_download(state: State<'_, AppState>, model_id: String) -> Result<(), String> {
	let pauses = state
		.download_pauses
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	match pauses.get(&model_id) {
		Some(entry) if !entry.paused => {
			entry.token.store(true, Ordering::Relaxed);
			Ok(())
		}
		_ => Err(format!("no download in progress for {model_id}")),
	}
}

/// What to do with a finished download. Routed through the same plan the
/// model loader uses instead of comparing model ids, so the auto-load can
/// never contradict the selected routing: external STT or an explicit
/// Apple Speech selection loads no whisper even when it is the recorded
/// stt model, and external LLM mode loads no local engine. Explicit Apple
/// on an unsupported system keeps the whisper fallback (the plan stands
/// whisper in), and auto keeps a downloaded whisper hot behind Apple.
enum DownloadPlan {
	/// The model the loader's plan wants: load it now, at this settings
	/// generation.
	LoadSelected(u64),
	/// Nothing local is set up for this kind yet, so the finished
	/// download is the first usable model: make it the selected one and
	/// load it. Without this, following the "recommended model" hint
	/// (smallest, not the catalog default) ended with a downloaded model
	/// that was never used until the user found the "Use" button.
	ActivateThenLoad,
	/// Another model already handles this kind: leave the selection
	/// alone (the new model stays available behind "Use").
	Nothing,
}

fn download_plan(
	state: &AppState,
	spec: &crate::models::ModelSpec,
	apple_available: bool,
) -> DownloadPlan {
	let generation = state.ai_settings_generation.load(Ordering::SeqCst);
	let settings = state.ai_settings();
	let plan = crate::plan_model_load(&settings, apple_available, |candidate| {
		state.is_model_downloaded(candidate)
	});
	let wanted = match spec.kind {
		ModelKind::Llm => plan.llm == crate::LlmPlan::Load(spec.id),
		ModelKind::Stt => plan.whisper == crate::WhisperPlan::Load(spec.id),
	};
	if wanted {
		return DownloadPlan::LoadSelected(generation);
	}
	// Missing is only ever reached with local routing (externals plan
	// External/Unload), so no extra external check is needed here.
	let nothing_local = match spec.kind {
		ModelKind::Llm => plan.llm == crate::LlmPlan::Missing,
		ModelKind::Stt => plan.whisper == crate::WhisperPlan::Missing,
	};
	if nothing_local {
		DownloadPlan::ActivateThenLoad
	} else {
		DownloadPlan::Nothing
	}
}

/// Patch the settings for `spec` becoming the active engine of its
/// kind; applied to the LATEST state through mutate_ai_settings, so a
/// concurrent settings save can never be overwritten by a stale full
/// snapshot. Activating a local LLM also switches chats off an external
/// endpoint: otherwise the model would load but never be used.
fn apply_activation(settings: &mut crate::models::AiSettings, spec: &crate::models::ModelSpec) {
	match spec.kind {
		ModelKind::Llm => {
			settings.llm_mode = crate::models::LlmMode::Local;
			settings.llm_model = spec.id.to_string();
		}
		ModelKind::Stt => {
			settings.stt_model = spec.id.to_string();
		}
	}
}

/// [`apply_activation`] for an explicit "Use" on a model row: the
/// person asked for THIS model, so the routing follows it as well. For
/// a speech model that means local transcription by the local engine -
/// with Apple Speech (chosen, or picked by auto) or the external
/// endpoint in front, the model would load, occupy memory and never
/// transcribe, while its row kept offering "Use". The LLM half of the
/// same rule lives in [`apply_activation`]. A finished download does
/// not go through here: it must not overturn an engine choice.
fn apply_explicit_activation(
	settings: &mut crate::models::AiSettings,
	spec: &crate::models::ModelSpec,
	apple_available: bool,
) {
	apply_activation(settings, spec);
	if spec.kind == ModelKind::Stt {
		if settings.uses_external_stt() {
			settings.stt_mode = crate::models::SttMode::Local;
		}
		if settings.stt_engine.effective_with(apple_available)
			!= crate::models::SpeechEngine::Whisper
		{
			settings.stt_engine = crate::models::SpeechEngine::Whisper;
		}
	}
}

/// Explicitly activate (and load if needed) a downloaded model. The
/// settings row is only updated once the engine actually loaded, so the
/// recorded active model can never disagree with the runtime.
#[tauri::command]
pub async fn activate_model(app: tauri::AppHandle, model_id: String) -> Result<(), String> {
	// The downloaded-check stats the hub cache (blocking), so it runs
	// on the blocking pool like the load below - and off the main
	// thread, where this ran before the command was async.
	let app_for_check = app.clone();
	let model_id_for_check = model_id.clone();
	let spec = tauri::async_runtime::spawn_blocking(
		move || -> Result<crate::models::ModelSpec, String> {
			let state = app_for_check.state::<AppState>();
			let model_id = model_id_for_check;
			let spec = find_model(&model_id, ModelKind::Llm)
				.or_else(|| find_model(&model_id, ModelKind::Stt))
				.ok_or_else(|| format!("unknown model {model_id}"))?
				.clone();
			if !state.is_model_downloaded(&spec) {
				return Err("model is not downloaded".into());
			}
			Ok(spec)
		},
	)
	.await
	.map_err(|e| format!("activation task failed: {e}"))??;

	let work_app = app.clone();
	// Await the load so the invoke result tells the caller whether the
	// engine actually activated: load_llm/load_stt refuse concurrent
	// loads ("a model is already loading") and fail on bad files, and
	// fire-and-forgetting made the UI believe activation succeeded. The
	// whole body is write-guarded: the activation persists the settings
	// row at the end.
	crate::commands::run_blocking_write(app, "activation", move |state| {
		match match spec.kind {
			ModelKind::Llm => state.load_llm(&work_app, &spec),
			ModelKind::Stt => state.load_stt(&work_app, &spec),
		} {
			Ok(()) => {
				// the settings row is only updated once the engine actually
				// loaded, so the recorded active model can never disagree
				// with the runtime; the patch applies to the LATEST state,
				// so a settings save that landed while the engine was
				// loading survives this commit
				let apple_available = crate::apple::speech_available();
				state
					.mutate_ai_settings(|s| {
						apply_explicit_activation(s, &spec, apple_available);
						Ok(())
					})
					.map(|_| ())
			}
			Err(e) => Err(e),
		}
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::{register_download, unregister_download};
	use crate::AppState;
	use std::sync::atomic::Ordering;

	fn temp_state(name: &str) -> (AppState, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("models")).expect("make models dir");
		let db = crate::db::Db::open(&dir.path().join(format!("{name}.db"))).expect("open test db");
		(AppState::new(db, dir.path().to_path_buf()), dir)
	}

	#[test]
	fn delete_is_blocked_by_download_bookkeeping_only() {
		let (state, _dir) = temp_state("blocked");
		let spec = crate::models::find_model("whisper-tiny-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		assert_eq!(state.delete_blocked_by_download(spec), None);

		register_download(&state, spec.id).expect("register");
		assert!(
			state.delete_blocked_by_download(spec).is_some(),
			"downloading"
		);
		unregister_download(&state, spec.id);

		// A load of this kind is not a guard arm: the delete holds the
		// engine slot claim while re-checking this guard, and the claim
		// itself owns the loading flag - checking it here would refuse
		// every claimed delete. Load exclusivity is the claim's job.
		state.stt_loading.store(true, Ordering::SeqCst);
		assert_eq!(
			state.delete_blocked_by_download(spec),
			None,
			"load exclusivity is the slot claim's job, not this guard's"
		);
		state.stt_loading.store(false, Ordering::SeqCst);
		state.llm_loading.store(true, Ordering::SeqCst);
		assert_eq!(state.delete_blocked_by_download(spec), None);
	}

	#[test]
	fn a_finished_download_stays_undeletable_until_its_auto_load_starts() {
		let (state, _dir) = temp_state("handoff");
		let spec = crate::models::find_model("whisper-tiny-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		register_download(&state, spec.id).expect("register");
		// the transfer is done: the UI must stop showing "downloading"...
		super::finish_download_progress(&state, spec.id);
		assert!(!state
			.download_progress
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains_key(spec.id));
		// ...but until the auto-load has claimed the engine slot, a delete
		// would remove the file the load is about to open
		assert!(
			state.delete_blocked_by_download(spec).is_some(),
			"delete slipped in between the download and its auto-load"
		);
		assert!(
			register_download(&state, spec.id).is_err(),
			"a second download must not reuse the slot either"
		);
		// the guard's cleanup (after the auto-load) frees everything
		unregister_download(&state, spec.id);
		assert_eq!(state.delete_blocked_by_download(spec), None);
	}

	#[test]
	fn activating_a_model_records_it_for_its_kind_only() {
		use crate::models::{find_model, LlmMode, ModelKind};
		let (state, _dir) = temp_state("activate");
		let mut before = state.ai_settings();
		before.llm_mode = LlmMode::External;
		before.stt_model = "whisper-tiny-en".into();

		let llm = find_model("gemma-4-E4B", ModelKind::Llm).unwrap();
		let mut after = before.clone();
		super::apply_activation(&mut after, llm);
		assert_eq!(after.llm_model, "gemma-4-E4B");
		assert_eq!(
			after.llm_mode,
			LlmMode::Local,
			"a local model activated while chats use an endpoint must take over"
		);
		assert_eq!(after.stt_model, "whisper-tiny-en", "STT untouched");

		let stt = find_model("whisper-small-en", ModelKind::Stt).unwrap();
		let mut after = before.clone();
		super::apply_activation(&mut after, stt);
		assert_eq!(after.stt_model, "whisper-small-en");
		assert_eq!(after.llm_mode, LlmMode::External, "LLM mode untouched");
		assert_eq!(after.llm_model, before.llm_model);
	}

	#[test]
	fn activation_and_a_concurrent_settings_save_both_survive() {
		use crate::models::{find_model, LlmMode, ModelKind};
		let (state, _dir) = temp_state("activate-race");
		let state = std::sync::Arc::new(state);
		let llm = find_model("gemma-4-E4B", ModelKind::Llm).unwrap();

		// A settings save and an activation commit (which finishes a
		// multi-second engine load before touching settings) race; both
		// are poised on the barrier. Whichever lands last must not roll
		// the other back.
		let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
		let a_state = state.clone();
		let a_barrier = barrier.clone();
		let a = std::thread::spawn(move || {
			a_barrier.wait();
			a_state
				.mutate_ai_settings(|s| {
					super::apply_activation(s, llm);
					Ok(())
				})
				.expect("activation patch commits");
		});
		let b_state = state.clone();
		let b = std::thread::spawn(move || {
			barrier.wait();
			b_state
				.mutate_ai_settings(|s| {
					s.apply_updates(&serde_json::json!({ "sttLanguage": "fr-FR" }))
				})
				.expect("settings save commits");
		});
		a.join().unwrap();
		b.join().unwrap();

		assert_eq!(state.ai_settings().stt_language, "fr-FR");
		assert_eq!(state.ai_settings().llm_model, "gemma-4-E4B");
		assert_eq!(state.ai_settings().llm_mode, LlmMode::Local);
	}

	#[test]
	fn a_finished_stt_download_auto_loads_only_when_the_plan_loads_whisper() {
		use super::DownloadPlan;
		use crate::models::{SpeechEngine, SttMode};
		let (state, _dir) = temp_state("auto-stt");
		let spec = crate::models::find_model("whisper-small-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		std::fs::write(state.model_path(spec), b"stub").expect("downloaded file");

		// local whisper routing: the plan loads it
		state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Whisper;
				s.stt_mode = SttMode::Local;
				s.stt_model = spec.id.to_string();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::LoadSelected(_)
			),
			"whisper routing loads the downloaded whisper model"
		);

		// external STT selected: no whisper load even though it is the
		// recorded stt model
		state
			.mutate_ai_settings(|s| {
				s.stt_mode = SttMode::External;
				s.ext_stt_base_url = "http://localhost:9000".into();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::Nothing
			),
			"external STT routing must not load whisper"
		);

		// explicit Apple speech on a supporting system: whisper freed
		state
			.mutate_ai_settings(|s| {
				s.stt_mode = SttMode::Local;
				s.stt_engine = SpeechEngine::Apple;
				s.ext_stt_base_url = String::new();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::Nothing
			),
			"explicit Apple speech must not load whisper"
		);

		// explicit Apple on an unsupported system: whisper stands in
		assert!(
			matches!(
				super::download_plan(&state, spec, false),
				DownloadPlan::LoadSelected(_)
			),
			"the Apple-unsupported fallback loads whisper"
		);

		// auto keeps a downloaded whisper hot behind Apple
		state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Auto;
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::LoadSelected(_)
			),
			"auto keeps whisper loaded as the fallback"
		);

		// a second downloaded whisper while one is already selected and
		// downloaded: the selection stays put
		let other = crate::models::find_model("whisper-tiny-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		std::fs::write(state.model_path(other), b"stub").expect("downloaded file");
		assert!(
			matches!(
				super::download_plan(&state, other, true),
				DownloadPlan::Nothing
			),
			"only the plan's model auto-loads"
		);
	}

	#[test]
	fn a_finished_llm_download_respects_the_current_llm_mode() {
		use super::DownloadPlan;
		use crate::models::LlmMode;
		let (state, _dir) = temp_state("auto-llm");
		let spec = crate::models::find_model("gemma-4-E4B", crate::models::ModelKind::Llm)
			.expect("catalog model");
		std::fs::write(state.model_path(spec), b"stub").expect("downloaded file");

		state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::Local;
				s.llm_model = spec.id.to_string();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::LoadSelected(_)
			),
			"local mode loads the downloaded llm"
		);

		state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::External;
				s.ext_llm_base_url = "http://localhost:9001".into();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, spec, true),
				DownloadPlan::Nothing
			),
			"external llm routing must not load the local engine"
		);
	}

	/// The first-run trap this plan fixes: the setup card recommends the
	/// smallest model, but only the catalog default was ever auto-loaded,
	/// so following the recommendation left a downloaded model unused.
	#[test]
	fn a_download_activates_when_nothing_local_is_set_up() {
		use super::DownloadPlan;
		use crate::models::{LlmMode, SpeechEngine, SttMode};
		let (state, _dir) = temp_state("auto-first");

		// fresh install, local routing, the selected default not downloaded
		state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::Local;
				s.llm_model = "gemma-4-E2B-qat".into();
				s.stt_engine = SpeechEngine::Whisper;
				s.stt_mode = SttMode::Local;
				s.stt_model = "whisper-base-en".into();
				Ok(())
			})
			.expect("commit");

		let llm = crate::models::find_model("minicpm5-2b", crate::models::ModelKind::Llm)
			.expect("catalog model");
		assert!(
			matches!(
				super::download_plan(&state, llm, true),
				DownloadPlan::ActivateThenLoad
			),
			"the first downloaded llm must become the active one"
		);

		let stt = crate::models::find_model("whisper-tiny-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		assert!(
			matches!(
				super::download_plan(&state, stt, true),
				DownloadPlan::ActivateThenLoad
			),
			"the first downloaded whisper model must become the active one"
		);

		// auto engine with Apple available also wants a fallback whisper:
		// nothing is downloaded yet, so the first whisper still activates
		state
			.mutate_ai_settings(|s| {
				s.stt_engine = SpeechEngine::Auto;
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, stt, true),
				DownloadPlan::ActivateThenLoad
			),
			"Apple-auto still activates the first downloaded whisper fallback"
		);

		// an external LLM is not "nothing set up": a local download must
		// never steal the selection from the endpoint
		state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::External;
				s.ext_llm_base_url = "http://localhost:9001".into();
				Ok(())
			})
			.expect("commit");
		assert!(
			matches!(
				super::download_plan(&state, llm, true),
				DownloadPlan::Nothing
			),
			"external LLM routing keeps the local download passive"
		);

		// once a local llm is usable, later downloads stay passive
		state
			.mutate_ai_settings(|s| {
				s.llm_mode = LlmMode::Local;
				s.llm_model = llm.id.to_string();
				Ok(())
			})
			.expect("commit");
		std::fs::write(state.model_path(llm), b"stub").expect("downloaded file");
		let gemma = crate::models::find_model("gemma-4-E2B-qat", crate::models::ModelKind::Llm)
			.expect("catalog model");
		assert!(
			matches!(
				super::download_plan(&state, gemma, true),
				DownloadPlan::Nothing
			),
			"a usable selection must survive another download"
		);
	}

	/// A download that ends (or never really starts) must release its slot,
	/// or the model is stuck as "downloading" until app restart.
	#[test]
	fn registration_is_atomic_and_cleanup_releases_the_slot() {
		let (state, _dir) = temp_state("slot");
		let (cancel, _pause) = register_download(&state, "m").expect("first registration wins");
		cancel.store(true, Ordering::Relaxed);

		// both maps carry the entry, sharing the same cancel token
		assert!(state
			.download_progress
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains_key("m"));
		let token = state
			.download_cancels
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get("m")
			.cloned()
			.expect("cancel token registered alongside progress");
		assert!(token.load(Ordering::Relaxed));

		// a second registration while the first holds the slot is refused
		assert!(register_download(&state, "m").is_err());

		// once the guard's cleanup runs, the slot is reusable
		unregister_download(&state, "m");
		assert!(!state
			.download_progress
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains_key("m"));
		assert!(state
			.download_cancels
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get("m")
			.is_none());
		assert!(register_download(&state, "m").is_ok());
	}

	#[test]
	fn pause_bookkeeping_survives_the_task_and_a_resume_resets_it() {
		let (state, _dir) = temp_state("pause");
		let (cancel, pause) = register_download(&state, "m").expect("register");
		assert!(!cancel.load(Ordering::Relaxed));
		assert!(!pause.load(Ordering::Relaxed));

		// the UI pauses the transfer...
		pause.store(true, Ordering::Relaxed);
		// ...and the download task records where it stopped before its
		// guard drops
		{
			let mut pauses = state
				.download_pauses
				.lock()
				.unwrap_or_else(|e| e.into_inner());
			let entry = pauses.get_mut("m").expect("pause entry");
			entry.pct = 42.0;
			entry.paused = true;
		}
		unregister_download(&state, "m");

		// the paused entry outlives its task: Resume needs its pct
		let paused = state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get("m")
			.map(|entry| (entry.paused, entry.pct));
		assert_eq!(paused, Some((true, 42.0)));

		// a resume (a fresh registration) clears the marker
		let _ = register_download(&state, "m").expect("resume registers");
		let resumed = state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get("m")
			.map(|entry| (entry.paused, entry.pct));
		assert_eq!(resumed, Some((false, 0.0)));

		// a plain (never paused) unregister cleans up everything
		unregister_download(&state, "m");
		assert!(!state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains_key("m"));
	}

	#[test]
	fn a_completed_download_clears_a_stale_pause_marker() {
		let (state, _dir) = temp_state("pausefin");
		let _ = register_download(&state, "m").expect("register");
		{
			let mut pauses = state
				.download_pauses
				.lock()
				.unwrap_or_else(|e| e.into_inner());
			if let Some(entry) = pauses.get_mut("m") {
				entry.pct = 90.0;
				entry.paused = true;
			}
		}
		super::finish_download_progress(&state, "m");
		assert!(!state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.contains_key("m"));
		unregister_download(&state, "m");
	}

	#[test]
	fn progress_rate_reports_smoothed_speed_and_eta() {
		let mut rate = super::ProgressRate::new(1_000_000);
		let start = std::time::Instant::now();
		// the first report has no baseline
		assert_eq!(rate.update_at(0, start), None);
		// 100 kB in 2 s -> 50 kB/s, 900 kB left -> 18 s
		let first = rate.update_at(100_000, start + std::time::Duration::from_secs(2));
		assert_eq!(first, Some((50_000.0, 18)));
		// a non-advancing sample is ignored
		assert_eq!(
			rate.update_at(100_000, start + std::time::Duration::from_secs(4)),
			None
		);
		// 200 kB more in 2 s (100 kB/s sample): 0.7*50k + 0.3*100k = 65 kB/s
		let second = rate.update_at(300_000, start + std::time::Duration::from_secs(4));
		assert_eq!(second, Some((65_000.0, 11)));
		// an unknown total or an indeterminate pct reports nothing
		let mut unknown = super::ProgressRate::new(0);
		assert_eq!(unknown.update(10.0), None);
		let mut known = super::ProgressRate::new(1_000);
		assert_eq!(known.update(-1.0), None);
	}

	#[test]
	fn hashing_a_resumed_prefix_does_not_count_as_transfer_time() {
		let mut rate = super::ProgressRate::new(5_000_000);
		let start = std::time::Instant::now();
		let at = |ms: u64| start + std::time::Duration::from_millis(ms);
		// the resume position, 10 s of hashing, the position again
		assert_eq!(rate.update_at(4_000_000, at(0)), None);
		assert_eq!(rate.update_at(4_000_000, at(10_000)), None);
		// the first chunk follows at once: too short to be a sample
		assert_eq!(rate.update_at(4_016_000, at(10_001)), None);
		// 100 kB in the 500 ms since the hashing ended -> 200 kB/s
		assert_eq!(rate.update_at(4_100_000, at(10_500)), Some((200_000.0, 5)));
	}

	struct RecordingEvents(std::sync::Mutex<Vec<String>>);

	impl crate::StatusEvents for RecordingEvents {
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

	/// The production delete wiring through the real runtime slots: no
	/// engine is resident in a test state, so nothing is published and
	/// the app copy still goes. The cache list is injected so the test
	/// never touches the developer's real hub cache.
	#[test]
	fn delete_model_events_removes_the_app_copy_through_the_real_slot() {
		use std::time::Duration;
		let (state, _dir) = temp_state("del-cmd");
		let spec = crate::models::find_model("whisper-small-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		std::fs::write(state.model_path(spec), b"stub").expect("model file");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));

		super::delete_model_events(&state, &events, spec, &[], Duration::from_secs(5), false)
			.expect("the delete succeeds");

		assert!(
			!state.model_path(spec).is_file(),
			"the app copy is removed through the real slot path"
		);
		assert!(
			events.0.lock().unwrap().is_empty(),
			"no engine was resident: nothing to publish: {:?}",
			events.0.lock().unwrap()
		);

		let err =
			super::delete_model_events(&state, &events, spec, &[], Duration::from_secs(5), false)
				.expect_err("nothing is left to delete");
		assert_eq!(err, "model file not found");
	}
	/// A multi-file model goes as a whole: every file's snapshot link
	/// and blob, published side by side by the download, plus the link
	/// folder a scattered layout was loaded from.
	#[test]
	fn delete_removes_every_file_of_a_multi_file_model() {
		use std::time::Duration;
		let (state, _dir) = temp_state("del-multi");
		let cache = tempfile::tempdir().expect("cache");
		let spec = crate::models::find_model("parakeet-tdt-0.6b-v3", crate::models::ModelKind::Stt)
			.expect("catalog model");
		let files = spec.all_file_specs();
		for file in &files {
			let blob = crate::models::hf_blob_path(cache.path(), file);
			std::fs::create_dir_all(blob.parent().unwrap()).expect("blobs dir");
			std::fs::write(&blob, file.filename).expect("blob");
			crate::models::materialize_snapshot_in(cache.path(), file, spec.sha256)
				.expect("publish");
		}
		// every file resolves from the one snapshot folder of the main file
		let folder = crate::models::hf_cache_model_path(cache.path(), spec)
			.and_then(|p| p.parent().map(std::path::Path::to_path_buf))
			.expect("main file published");
		for file in &files {
			assert_eq!(
				crate::models::hf_cache_model_path(cache.path(), file),
				Some(folder.join(file.filename))
			);
		}
		std::fs::create_dir_all(state.models_dir().join(spec.id)).expect("link folder");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));

		super::delete_model_events(
			&state,
			&events,
			spec,
			&[cache.path().to_path_buf()],
			Duration::from_secs(5),
			false,
		)
		.expect("the delete succeeds");

		for file in &files {
			assert!(
				crate::models::hf_cache_model_path(cache.path(), file).is_none(),
				"{} is unpublished",
				file.filename
			);
			assert!(
				!crate::models::hf_blob_path(cache.path(), file).exists(),
				"{}'s blob is removed",
				file.filename
			);
		}
		assert!(
			!state.models_dir().join(spec.id).exists(),
			"link folder removed"
		);
	}

	#[test]
	fn a_load_cancel_without_a_load_is_dropped_instead_of_kept_for_the_next_one() {
		let (state, _dir) = temp_state("cancel-load");
		// nothing holds the LLM slot: the request has no load to cancel,
		// and a flag left behind would abort the next, unrelated load
		// at its first progress callback
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));
		assert!(!super::request_llm_load_cancel(&state, &events));
		assert!(
			!state.llm_load_cancel.load(Ordering::Relaxed),
			"no stale cancel is left for a later load"
		);

		// a load in flight: the cancel is delivered
		state.llm_loading.store(true, Ordering::SeqCst);
		assert!(super::request_llm_load_cancel(&state, &events));
		assert!(state.llm_load_cancel.load(Ordering::Relaxed));
	}

	#[test]
	fn a_startup_load_can_be_cancelled_before_it_holds_the_slot() {
		use crate::models::{EngineStatus, StartupLoad};
		let (state, _dir) = temp_state("cancel-announced");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));
		// startup says "loading" while the migration still runs
		*state.llm_status.lock().unwrap() = EngineStatus::loading("gemma-4-E4B");
		*state.startup_llm_load.lock().unwrap() = StartupLoad::Announced(0);

		assert!(super::request_llm_load_cancel(&state, &events));
		assert_eq!(
			*state.llm_status.lock().unwrap(),
			EngineStatus::error(Some("gemma-4-E4B"), crate::models::LOAD_CANCELLED)
		);
		assert_eq!(
			*events.0.lock().unwrap(),
			["llm:Error:Some(\"gemma-4-E4B\")"]
		);
		assert!(
			!state.llm_load_cancel.load(Ordering::Relaxed),
			"no stale cancel is left for a later load"
		);
		assert!(!state.llm_loading.load(Ordering::SeqCst), "slot released");
		// a load decided by a later save is not the one that was cancelled
		assert!(state.begin_announced_llm_load(1));
		assert!(!state.begin_announced_llm_load(0), "startup skips its load");
	}

	fn mark_paused(state: &AppState, model_id: &str, pct: f64) {
		let _ = register_download(state, model_id).expect("register");
		{
			let mut pauses = state
				.download_pauses
				.lock()
				.unwrap_or_else(|e| e.into_inner());
			let entry = pauses.get_mut(model_id).expect("pause entry");
			entry.pct = pct;
			entry.paused = true;
		}
		unregister_download(state, model_id);
	}

	fn pause_entry(state: &AppState, model_id: &str) -> Option<bool> {
		state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.get(model_id)
			.map(|entry| entry.paused)
	}

	#[test]
	fn discarding_a_paused_download_succeeds_even_with_nothing_on_disk() {
		use std::time::Duration;
		let (state, _dir) = temp_state("discard");
		let spec = crate::models::find_model("whisper-small-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));
		// paused while still waiting for the server's headers: no byte
		// was staged, so there is no file for the delete to remove
		mark_paused(&state, spec.id, 0.0);

		let discarded = super::delete_model_and_pause_marker(
			&state,
			&events,
			spec,
			&[],
			Duration::from_secs(5),
		)
		.expect("Discard is not a 'model file not found' failure");

		assert!(
			discarded,
			"the caller is told to emit the event that clears the UI's paused row"
		);
		assert_eq!(pause_entry(&state, spec.id), None, "the marker is gone");

		// with neither a marker nor a file, a delete has nothing to do
		let err = super::delete_model_and_pause_marker(
			&state,
			&events,
			spec,
			&[],
			Duration::from_secs(5),
		)
		.expect_err("nothing is left to delete");
		assert_eq!(err, "model file not found");
	}

	#[test]
	fn discarding_a_paused_download_removes_its_staged_bytes() {
		use std::time::Duration;
		let (state, _dir) = temp_state("discard-part");
		let cache = tempfile::tempdir().expect("cache");
		let spec = crate::models::find_model("whisper-small-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));
		let part = crate::models::part_path(&crate::models::hf_blob_path(cache.path(), spec));
		std::fs::create_dir_all(part.parent().unwrap()).expect("blobs dir");
		std::fs::write(&part, b"staged prefix").expect("staged part");
		mark_paused(&state, spec.id, 30.0);

		let discarded = super::delete_model_and_pause_marker(
			&state,
			&events,
			spec,
			&[cache.path().to_path_buf()],
			Duration::from_secs(5),
		)
		.expect("discard");

		assert!(discarded);
		assert!(!part.exists(), "the staged prefix is removed");
		assert_eq!(pause_entry(&state, spec.id), None);
	}

	#[test]
	fn a_refused_delete_leaves_the_running_downloads_pause_control_alone() {
		use std::time::Duration;
		let (state, _dir) = temp_state("refused-delete");
		let spec = crate::models::find_model("whisper-small-en", crate::models::ModelKind::Stt)
			.expect("catalog model");
		let events = RecordingEvents(std::sync::Mutex::new(Vec::new()));
		// Resume followed at once by Discard: the model is downloading
		// again when the delete arrives
		let (_cancel, pause) = register_download(&state, spec.id).expect("register");

		let err = super::delete_model_and_pause_marker(
			&state,
			&events,
			spec,
			&[],
			Duration::from_secs(5),
		)
		.expect_err("a downloading model cannot be deleted");
		assert_eq!(err, "model is currently downloading");

		// the refused delete must not have eaten the pause entry: Pause
		// has to keep working on the transfer that is still running
		assert_eq!(pause_entry(&state, spec.id), Some(false));
		let pauses = state
			.download_pauses
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let entry = pauses.get(spec.id).expect("pause entry survives");
		entry.token.store(true, Ordering::Relaxed);
		assert!(
			pause.load(Ordering::Relaxed),
			"the entry still controls the running download"
		);
	}

	#[test]
	fn using_a_speech_model_routes_transcription_to_it() {
		use crate::models::{find_model, LlmMode, ModelKind, SpeechEngine, SttMode};
		let (state, _dir) = temp_state("explicit-activate");
		let stt = find_model("whisper-small-en", ModelKind::Stt).unwrap();
		let base = state.ai_settings();

		// Apple Speech chosen explicitly: "Use" on a local speech model
		// means that model transcribes - not "load it and keep using
		// Apple Speech"
		let mut apple = base.clone();
		apple.stt_engine = SpeechEngine::Apple;
		super::apply_explicit_activation(&mut apple, stt, true);
		assert_eq!(apple.stt_model, "whisper-small-en");
		assert_eq!(apple.stt_engine, SpeechEngine::Whisper);

		// auto on a system where auto means Apple Speech: same
		let mut auto_apple = base.clone();
		auto_apple.stt_engine = SpeechEngine::Auto;
		super::apply_explicit_activation(&mut auto_apple, stt, true);
		assert_eq!(auto_apple.stt_engine, SpeechEngine::Whisper);

		// auto where the local engine already transcribes: the engine
		// choice is left as the person set it
		let mut auto_local = base.clone();
		auto_local.stt_engine = SpeechEngine::Auto;
		super::apply_explicit_activation(&mut auto_local, stt, false);
		assert_eq!(auto_local.stt_engine, SpeechEngine::Auto);
		assert_eq!(auto_local.stt_model, "whisper-small-en");

		// the external endpoint in front: back to this computer
		let mut external = base.clone();
		external.stt_engine = SpeechEngine::Whisper;
		external.stt_mode = SttMode::External;
		external.ext_stt_base_url = "http://localhost:9000".into();
		external.llm_mode = LlmMode::External;
		super::apply_explicit_activation(&mut external, stt, false);
		assert_eq!(external.stt_mode, SttMode::Local);
		assert_eq!(
			external.llm_mode,
			LlmMode::External,
			"the LLM routing is untouched"
		);

		// a finished download only records the model: it must not
		// overturn an explicit engine choice
		let mut downloaded = base.clone();
		downloaded.stt_engine = SpeechEngine::Apple;
		super::apply_activation(&mut downloaded, stt);
		assert_eq!(downloaded.stt_engine, SpeechEngine::Apple);
		assert_eq!(downloaded.stt_model, "whisper-small-en");
	}

	#[test]
	fn cancelling_a_multi_file_download_takes_back_the_files_that_landed() {
		let cache = tempfile::tempdir().expect("cache");
		let spec = crate::models::find_model("parakeet-tdt-0.6b-v3", crate::models::ModelKind::Stt)
			.expect("catalog model");
		let files = spec.all_file_specs();
		// the encoder and the first companion finished and were
		// published; the cancel lands while the next file transfers
		for file in &files[..2] {
			let blob = crate::models::hf_blob_path(cache.path(), file);
			std::fs::create_dir_all(blob.parent().unwrap()).expect("blobs dir");
			std::fs::write(&blob, file.filename).expect("blob");
			crate::models::materialize_snapshot_in(cache.path(), file, spec.sha256)
				.expect("publish");
		}
		let repo = crate::models::hf_blob_path(cache.path(), spec)
			.parent()
			.and_then(std::path::Path::parent)
			.expect("repo dir")
			.to_path_buf();
		// another tool fetched the first companion into its own (commit
		// named) snapshot: that copy is not this download's to remove
		#[cfg(target_family = "unix")]
		let foreign = {
			let foreign = repo.join("snapshots").join("commit-of-another-tool");
			std::fs::create_dir_all(&foreign).expect("foreign snapshot");
			std::os::unix::fs::symlink(
				std::path::Path::new("../../blobs").join(files[1].sha256),
				foreign.join(files[1].filename),
			)
			.expect("foreign link");
			foreign
		};

		super::discard_published_files(cache.path(), spec);

		assert!(
			!crate::models::hf_blob_path(cache.path(), spec).exists(),
			"the finished main file no longer occupies the disk"
		);
		assert!(
			!repo.join("snapshots").join(spec.sha256).exists(),
			"the model's own snapshot folder is gone"
		);
		#[cfg(target_family = "unix")]
		{
			assert!(
				foreign.join(files[1].filename).is_file(),
				"another tool's snapshot entry still resolves"
			);
			assert!(crate::models::hf_blob_path(cache.path(), &files[1]).is_file());
		}
		#[cfg(not(target_family = "unix"))]
		assert!(!crate::models::hf_blob_path(cache.path(), &files[1]).exists());
	}

	#[test]
	fn a_model_too_large_for_the_machine_is_flagged() {
		use crate::models::{find_model, ModelKind};
		let (state, _dir) = temp_state("memory");
		let settings = state.ai_settings();
		let large = find_model("gemma-4-E4B", ModelKind::Llm).unwrap();
		const GB: u64 = 1024 * 1024 * 1024;

		// a 5.2 GB model on an 8 GB laptop: flagged, with both figures
		let warning =
			super::memory_warning(large, &settings, 8 * GB, |_| false).expect("too large for 8 GB");
		assert!(warning.contains("8 GB"), "names the machine: {warning}");
		// the same model with room to spare: nothing to say
		assert_eq!(
			super::memory_warning(large, &settings, 32 * GB, |_| false),
			None
		);

		// the estimate covers the weights, the KV cache of the window
		// and the other kind's selected model when it is downloaded
		let alone = super::estimated_memory_bytes(large, &settings, |_| false);
		let window = crate::llm::DEFAULT_N_CTX as u64;
		assert_eq!(
			alone,
			large.total_size_bytes() + super::kv_bytes_per_token(large) * window
		);
		let speech = find_model(&settings.stt_model, ModelKind::Stt).expect("default stt model");
		assert_eq!(
			super::estimated_memory_bytes(large, &settings, |_| true),
			alone + speech.total_size_bytes()
		);
	}
}
