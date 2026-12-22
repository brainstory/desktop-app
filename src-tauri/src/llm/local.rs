//! The in-process llama.cpp engine: model loading, prompt assembly and
//! the streaming output filters, with inference on a dedicated worker
//! thread that owns a persistent `LlamaContext`.
//!
//! `LlamaContext` borrows `LlamaModel`, so the two cannot both be
//! fields of one struct - the constructor moves them into a worker
//! thread instead, and [`LocalLlm`] keeps a request sender. The worker
//! creates the context as it starts, while the load still waits for it
//! (the full-window KV allocation - 1.5-2.35 GB at 16k ctx - happens
//! once per engine, not once per call, and a window that does not fit
//! fails the LOAD, where the loader can roll back, instead of every
//! later request) and reuses it: each request keeps the longest token
//! prefix it shares with what the context already holds, drops the KV
//! cells from the first differing token on, and decodes only the new
//! tail. No per-call context build, and no `state_seq_get`/`state_seq_set`
//! round-trip of the KV state through host RAM.
//!
//! Requests are one `mpsc` message each; the channel is the queue, so a
//! second concurrent `generate()` simply waits its turn (callers already
//! run inside `spawn_blocking`; `Sender::send` takes `&self`, so no
//! mutex is needed). Shutdown rides on channel close: the worker holds
//! only the `Receiver`, and the last [`LocalLlm`] dropping (vacate /
//! swap_engine) closes it - the thread then finishes any in-flight
//! request (whose caller still holds an `Arc`, keeping the engine alive
//! and the sender open) and exits. That last drop waits for the thread
//! (bounded, see [`Worker`]): the thread holds the model and the context,
//! so only then is the memory free for the next model and the file
//! unmapped for a delete.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;

use super::external::truncate_at_boundary;
use super::{
	approx_tokens, effective_ctx_for, neutralize_turn_markers, prompt_budget, result_token_cap,
	GenerationOutcome, StopReason, CONTEXT_TOO_SMALL_ERROR, MAX_NEW_TOKENS_RESPONSE,
};
use crate::types::ChatMessage;

/// If the worker reports no progress (a decoded prompt chunk or a
/// sampled token) for this long, the generation is treated as stalled.
/// Generously above even slow-CPU token and chunk times. The waiting
/// side enforces it (see [`pump_reply`]): the worker is inside
/// `llama_decode` while it matters and cannot check anything there.
const GENERATION_IDLE_TIMEOUT_SECS: u64 = 120;
/// The floor of the time ceiling for one generation; the ceiling itself
/// grows with the work to do, see [`generation_time_ceiling`].
const GENERATION_BASE_SECS: u64 = 900;
/// Thinking models (MiniCPM5) emit `<think>` reasoning before the answer;
/// reasoning tokens don't count against the answer budget but get this
/// separate allowance so a model reasoning forever can't stall a chat.
const MAX_THINK_TOKENS: u32 = 4096;
/// Prompt tokens are decoded in chunks of this size. The worker can
/// only notice a cancel between two `llama_decode` calls (the pinned
/// llama-cpp-2 exposes no abort callback), so the chunk bounds both the
/// cancel delay and the gap between progress reports. Metal decodes 512
/// tokens in well under a second; the CPU-only builds (everything but
/// Apple Silicon - no GPU backend is compiled in there) use a small
/// chunk, so a slow laptop at ~20 prompt tokens per second still reacts
/// within a few seconds instead of 25.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const PROMPT_DECODE_CHUNK: usize = 512;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
const PROMPT_DECODE_CHUNK: usize = 64;
/// How often the calling side of `generate()` polls the cancel flag
/// while waiting for worker output. The worker cannot see the caller's
/// `&AtomicBool` (it must not outlive the call), so cancellation is
/// bridged: the caller copies the flag into the request's shared abort
/// flag at this cadence - and on every arriving message - while the
/// worker checks abort between decode steps.
const CANCEL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// How long a cancelled call still waits for the worker to acknowledge
/// (it notices between two decode steps). Past this the call returns
/// "generation cancelled" on its own, so a decode that is slow - or
/// never returns - cannot hold the caller.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The time ceiling for one generation: a backstop only - stalls are
/// caught by the idle timeout - so it scales with the work instead of
/// ending healthy runs on slow machines. A fixed 900 s covered reading
/// the prompt AND writing a 4096-token document, which needs 4.6
/// tokens/s with no prompt at all. The base plus a second per four
/// prompt tokens still to decode and a second per token the model may
/// write keeps any machine that manages 4 prompt tokens/s and 1 output
/// token/s inside it.
pub(super) fn generation_time_ceiling(
	prompt_tokens: usize,
	output_cap: u32,
) -> std::time::Duration {
	std::time::Duration::from_secs(
		GENERATION_BASE_SECS
			.saturating_add(prompt_tokens as u64 / 4)
			.saturating_add(u64::from(output_cap)),
	)
}

/// Prompt room reserved for hidden reasoning, on top of the answer
/// budget. Without it a chat that fills the window to its budget leaves
/// a reasoning model ~300 tokens for reasoning AND answer, which it
/// spends on the reasoning. Gemma does not reason, and Qwen3.5 prompts
/// close an empty think block (see [`skip_default_thinking`]); every
/// other architecture gets an eighth of the window, capped at the
/// reasoning allowance itself.
pub(super) fn think_reserve_for(architecture: &str, built_ctx: u32) -> u32 {
	if architecture.starts_with("gemma") || architecture.starts_with("qwen35") {
		0
	} else {
		max_think_reserve(built_ctx)
	}
}

/// The reserve of an architecture that does reason.
pub(super) fn max_think_reserve(built_ctx: u32) -> u32 {
	MAX_THINK_TOKENS.min(built_ctx / 8)
}

/// How a live KV cache lines up with the next prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct KvReuse {
	/// First prompt position that still decodes. Cached cells from here
	/// on are dropped, so this is also how many cached tokens stay: on an
	/// exact repeat it is one short of the shared prefix, and the dropped
	/// final token is re-decoded rather than kept twice.
	pub(super) decode_from: usize,
}

impl KvReuse {
	/// The plan once the context was asked to drop its cells from
	/// `decode_from` on. `removed` is llama.cpp's answer: recurrent and
	/// hybrid memories (Qwen3.5) refuse a partial tail removal and then
	/// remove NOTHING, so the only consistent continuation is a full
	/// clear and a full decode - decoding from the split against cells
	/// that are still there fails with inconsistent positions.
	pub(super) fn after_tail_removal(self, removed: bool) -> KvReuse {
		if removed {
			self
		} else {
			KvReuse { decode_from: 0 }
		}
	}

	/// The cells the context holds once the tail has decoded through
	/// prompt position `decoded_to`: the surviving prefix plus however
	/// much of the tail actually decoded. The worker maintains this same
	/// state incrementally (truncate to `decode_from`, then extend per
	/// decoded chunk), so a cancelled or failed decode leaves an honest
	/// prefix - `decoded_to < prompt.len()` is exactly that case.
	pub(super) fn mirror_after<T: Clone>(
		&self,
		cached: &[T],
		prompt: &[T],
		decoded_to: usize,
	) -> Vec<T> {
		let mut mirror = cached[..self.decode_from].to_vec();
		mirror.extend_from_slice(&prompt[self.decode_from..decoded_to]);
		mirror
	}
}

/// Plan reusing a cache built from `cached` for `prompt`: only the tail
/// past the common prefix decodes, but at least the final prompt token
/// always does so logits exist for sampling even on an exact repeat.
/// None when nothing is shared.
pub(super) fn plan_kv_reuse<T: PartialEq>(cached: &[T], prompt: &[T]) -> Option<KvReuse> {
	let common = cached
		.iter()
		.zip(prompt.iter())
		.take_while(|(a, b)| a == b)
		.count();
	if common == 0 {
		return None;
	}
	Some(KvReuse {
		decode_from: common.min(prompt.len().saturating_sub(1)),
	})
}

/// Decode one token's bytes with a streaming UTF-8 decoder: a multi-byte
/// character can be split across tokens, so the decoder keeps the
/// incomplete tail for the next call. Mirrors the decode step llama-cpp-2
/// did inside LlamaModel::token_to_piece before 0.1.158 moved
/// detokenization to LlamaVocab, which returns raw bytes.
pub(super) fn decode_piece(
	decoder: &mut encoding_rs::Decoder,
	bytes: &[u8],
) -> Result<String, String> {
	// decode_to_string never grows its destination; this bound includes
	// any incomplete sequence held over from the previous token
	let capacity = decoder
		.max_utf8_buffer_length(bytes.len())
		.ok_or("token output is too large to decode")?;
	let mut out = String::with_capacity(capacity);
	let (result, read, _) = decoder.decode_to_string(bytes, &mut out, false);
	if !matches!(result, encoding_rs::CoderResult::InputEmpty) || read != bytes.len() {
		return Err("UTF-8 decoder did not consume the whole token".into());
	}
	Ok(out)
}

/// One generation job for the inference worker. The prompt is already
/// assembled and tokenized: `LlamaModel` is `Send + Sync` (and concurrent
/// generates already tokenized against it before the worker existed), so
/// that half of the old `generate()` stays on the calling thread. The
/// worker owns the context and runs decode + sampling.
struct GenRequest {
	/// The full prompt token stream, chat scaffolding included.
	tokens: Vec<LlamaToken>,
	/// The generation budget for this request (chat or summary cap).
	max_new: u32,
	/// Whether this is a summary generation (selects the sampling
	/// profile, as before).
	summarize: bool,
	temperature_override: Option<f32>,
	/// The worker-side cancel flag, bridged from the caller's
	/// `&AtomicBool` (see [`CANCEL_POLL_INTERVAL`]).
	abort: Arc<AtomicBool>,
	/// Per-request reply channel: chunks stream first, the final
	/// `Done` lands last (mpsc is FIFO, so the order holds).
	reply: ReplySender,
}

/// When the worker last gave a sign of life on the request it is
/// serving, shared by every call on one engine: a request waiting in the
/// queue gets no message of its own, and this is how it tells a worker
/// busy with another generation from one stuck in a decode.
#[derive(Default)]
struct WorkerPulse(std::sync::Mutex<Option<std::time::Instant>>);

impl WorkerPulse {
	/// The worker made progress on its current request.
	fn beat(&self) {
		self.set(Some(std::time::Instant::now()));
	}

	/// The worker answered its request and waits for the next one.
	fn rest(&self) {
		self.set(None);
	}

	fn set(&self, at: Option<std::time::Instant>) {
		*self.0.lock().unwrap_or_else(|e| e.into_inner()) = at;
	}

	/// How long the worker has been silent on the request it is serving;
	/// zero while it is not serving one.
	fn silent_for(&self) -> std::time::Duration {
		self.0
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.map_or(std::time::Duration::ZERO, |at| at.elapsed())
	}
}

/// The worker's side of one request's reply channel. Every message is
/// also recorded in the engine's [`WorkerPulse`].
struct ReplySender {
	messages: mpsc::Sender<WorkerMsg>,
	pulse: Arc<WorkerPulse>,
}

impl ReplySender {
	fn send(&self, message: WorkerMsg) -> Result<(), mpsc::SendError<WorkerMsg>> {
		if matches!(message, WorkerMsg::Done(_)) {
			self.pulse.rest();
		} else {
			self.pulse.beat();
		}
		self.messages.send(message)
	}
}

/// A message from the inference worker to one waiting `generate()` call.
enum WorkerMsg {
	/// One think-filtered piece of the response, delivered as produced.
	Chunk(String),
	/// The worker made progress without visible text: it picked the
	/// request up, decoded a prompt chunk, or sampled a reasoning token.
	/// Feeds the caller's idle timeout.
	Progress,
	/// The generation outcome.
	Done(Result<WorkerDone, String>),
}

/// What the worker hands back for a finished generation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerDone {
	/// The final, think-filtered text.
	text: String,
	/// Prompt token count.
	n_prompt: usize,
	stop: StopReason,
}

/// A failed generation on the worker.
struct WorkerFailure {
	message: String,
	/// The context can no longer be trusted (a failed decode: Metal
	/// latches an error state that only a new context clears) and must
	/// be rebuilt before the next request.
	reset_context: bool,
}

impl From<String> for WorkerFailure {
	fn from(message: String) -> Self {
		Self {
			message,
			reset_context: false,
		}
	}
}

impl From<&str> for WorkerFailure {
	fn from(message: &str) -> Self {
		message.to_string().into()
	}
}

impl WorkerFailure {
	/// A failed `llama_decode`. Only "no KV slot" leaves the context
	/// usable; any other failure may have poisoned the backend.
	fn decode(what: &str, error: llama_cpp_2::DecodeError) -> Self {
		Self {
			message: format!("{what}: {error}"),
			reset_context: !matches!(error, llama_cpp_2::DecodeError::NoKvCacheSlot),
		}
	}
}

/// How long dropping an engine waits for its inference thread to end.
/// An idle thread ends at once; the bound covers one stuck in a decode
/// that a stalled or cancelled call no longer waits for.
const WORKER_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// A worker thread and the channel that keeps it alive. Dropping it
/// closes the channel, which ends the thread after the request it is on,
/// and waits for that - for `exit_wait` at most, so a hung thread cannot
/// hang whoever drops the engine.
struct Worker<T> {
	/// None only while dropping
	requests: Option<mpsc::Sender<T>>,
	thread: std::thread::JoinHandle<()>,
	exit_wait: std::time::Duration,
}

impl<T> Worker<T> {
	fn send(&self, request: T) -> Result<(), String> {
		self.requests
			.as_ref()
			.and_then(|requests| requests.send(request).ok())
			.ok_or_else(|| "the inference worker is not running".to_string())
	}
}

impl<T> Drop for Worker<T> {
	fn drop(&mut self) {
		drop(self.requests.take());
		let deadline = std::time::Instant::now() + self.exit_wait;
		while !self.thread.is_finished() {
			if std::time::Instant::now() >= deadline {
				log::warn!(
					"the inference thread is still busy after {:?}; its memory is freed when it ends",
					self.exit_wait
				);
				return;
			}
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
	}
}

pub struct LocalLlm {
	/// The model, shared with the worker thread for prompt assembly on
	/// the calling thread (tokenize / chat template).
	model: Arc<LlamaModel>,
	pub model_id: String,
	/// general.architecture from the GGUF metadata
	architecture: String,
	/// The model's trained context length (`{arch}.context_length` GGUF
	/// metadata), when present. The effective context is clamped to this so
	/// a small-trained-context model isn't run with a silently-degrading
	/// oversized window.
	trained_ctx: Option<u32>,
	/// The context window this engine was actually built for:
	/// [`effective_ctx_for`] of the requested setting and the trained
	/// context at load time. A same-model settings change that alters it
	/// must rebuild the engine.
	built_ctx: u32,
	/// Requests for the inference worker. `send` takes `&self` and is
	/// internally synchronized, so concurrent `generate()` calls queue
	/// through the channel without a mutex; the channel closes when the
	/// last `LocalLlm` drops, which is the thread's shutdown signal (see
	/// the module doc). Declared after `model`: this struct's own
	/// reference to it must be gone when the drop here has waited for
	/// the thread's.
	worker: Worker<GenRequest>,
	/// The worker's last sign of life, for calls waiting in its queue.
	pulse: Arc<WorkerPulse>,
}

impl LocalLlm {
	pub fn load(
		backend: Arc<LlamaBackend>,
		path: &Path,
		model_id: &str,
		requested_ctx: u32,
	) -> Result<Self, String> {
		Self::load_with_progress(backend, path, model_id, requested_ctx, None)
	}

	/// [`Self::load`] with a load-progress observer: called with
	/// progress in 0..=1; returning `false` from it aborts the load
	/// (llama.cpp fails the load with an error).
	pub fn load_with_progress(
		backend: Arc<LlamaBackend>,
		path: &Path,
		model_id: &str,
		requested_ctx: u32,
		on_progress: Option<Box<dyn FnMut(f32) -> bool + Send>>,
	) -> Result<Self, String> {
		// Ask for every layer on the GPU. Only the Apple Silicon build has
		// a GPU backend (llama-cpp-2 enables Metal there by itself); no
		// Vulkan or CUDA feature is compiled in, so on Windows, Linux and
		// Intel Macs this is a no-op and everything runs on the CPU.
		let mut params = LlamaModelParams::default().with_n_gpu_layers(u32::MAX);
		if let Some(on_progress) = on_progress {
			params = params.with_progress_callback(on_progress);
		}
		let model = Arc::new(
			LlamaModel::load_from_file(&backend, path, &params)
				.map_err(|e| format!("failed to load model {path:?}: {e}"))?,
		);
		let architecture = model
			.meta_val_str("general.architecture")
			.unwrap_or_default();
		let trained_ctx = model
			.meta_val_str(&format!("{architecture}.context_length"))
			.ok()
			.and_then(|v| v.trim().parse::<u64>().ok())
			.filter(|v| *v > 0)
			.map(|v| v.min(u32::MAX as u64) as u32);
		let built_ctx = effective_ctx_for(requested_ctx, trained_ctx);
		if let Some(trained) = trained_ctx {
			log::info!(
				"model {model_id} ({architecture}) trained context: {trained} tokens; \
				 effective context: {built_ctx}"
			);
		}
		// Which device the model actually runs on, for bug reports: a slow
		// machine cannot be diagnosed from "model loaded" alone.
		let devices: Vec<String> = llama_cpp_2::list_llama_ggml_backend_devices()
			.into_iter()
			.map(|device| format!("{} ({})", device.name, device.backend))
			.collect();
		log::info!(
			"model {model_id} loaded; GPU offload {}; compute devices: {}",
			if backend.supports_gpu_offload() {
				"available"
			} else {
				"unavailable (CPU only)"
			},
			if devices.is_empty() {
				"none listed".to_string()
			} else {
				devices.join(", ")
			}
		);
		// The worker owns model + backend and the persistent context
		// (they cannot live in this struct: LlamaContext borrows
		// LlamaModel - see the module doc).
		let (tx, rx) = mpsc::channel();
		let (ready_tx, ready_rx) = mpsc::channel();
		let thread = std::thread::Builder::new()
			.name("llm-inference".to_string())
			.spawn({
				let model = Arc::clone(&model);
				let backend = Arc::clone(&backend);
				move || inference_worker(&model, &backend, built_ctx, rx, &ready_tx)
			})
			.map_err(|e| format!("failed to spawn the inference thread: {e}"))?;
		// from here on every way out waits for the thread, so a load that
		// fails below has freed its model before the caller rolls back
		let worker = Worker {
			requests: Some(tx),
			thread,
			exit_wait: WORKER_EXIT_WAIT,
		};
		// The context (KV cache and compute buffers for the whole window)
		// is allocated by the worker before it serves anything. Wait for
		// it: a window this machine cannot hold must fail the load - where
		// the caller can report it and roll back to the previous engine -
		// not every later message.
		match ready_rx.recv() {
			Ok(Ok(())) => {}
			Ok(Err(e)) => {
				return Err(format!(
					"failed to create a {built_ctx}-token context for {model_id} ({e}). \
					 The context window may be too large for this machine's memory; \
					 choose a smaller one under Settings > AI Models."
				));
			}
			Err(_) => return Err("the inference thread stopped while starting".into()),
		}
		Ok(Self {
			model,
			model_id: model_id.to_string(),
			architecture,
			trained_ctx,
			built_ctx,
			worker,
			pulse: Arc::default(),
		})
	}

	/// The context window this engine was built for.
	pub fn built_ctx(&self) -> u32 {
		self.built_ctx
	}

	/// The model's trained context length, when the GGUF reports one.
	pub fn trained_ctx(&self) -> Option<u32> {
		self.trained_ctx
	}

	fn apply_llama_template(
		&self,
		template: &LlamaChatTemplate,
		chat: &[LlamaChatMessage],
	) -> Result<String, String> {
		self.model
			.apply_chat_template(template, chat, true)
			.map_err(|e| format!("failed to apply chat template: {e}"))
	}

	/// Manual prompt format matching the model's native chat markers. Used
	/// when llama.cpp's built-in template applier can't handle the model's
	/// (e.g. the Gemma 4 canonical template, which its minja subset rejects).
	/// `system` and `messages` arrive already neutralized (see
	/// [`neutralize_turn_markers`]); escaping again here would double the
	/// backslashes.
	fn manual_prompt(&self, system: &str, messages: &[ChatMessage]) -> String {
		if self.architecture.starts_with("gemma") {
			// Gemma 4: <bos><|turn>role\ncontent<turn|>... ending with an
			// open model turn. The system turn (if any) comes first.
			let mut prompt = String::from("<bos>");
			if !system.trim().is_empty() {
				prompt.push_str(&format!("<|turn>system\n{}<turn|>\n", system.trim()));
			}
			for msg in messages {
				let role = if msg.role == "assistant" {
					"model"
				} else {
					"user"
				};
				let content = if role == "user" {
					msg.content.trim()
				} else {
					msg.content.as_str()
				};
				prompt.push_str(&format!("<|turn>{role}\n{content}<turn|>\n"));
			}
			prompt.push_str("<|turn>model\n");
			prompt
		} else if self.architecture.starts_with("qwen") {
			// ChatML (Qwen): <|im_start|>role\ncontent<|im_end|>... ending
			// with an open assistant turn.
			let mut prompt = String::new();
			if !system.trim().is_empty() {
				prompt.push_str(&format!(
					"<|im_start|>system\n{}<|im_end|>\n",
					system.trim()
				));
			}
			for msg in messages {
				let role = if msg.role == "assistant" {
					"assistant"
				} else {
					"user"
				};
				prompt.push_str(&format!("<|im_start|>{role}\n{}<|im_end|>\n", msg.content));
			}
			prompt.push_str("<|im_start|>assistant\n");
			skip_default_thinking(&self.architecture, prompt)
		} else {
			// last resort: plain concatenation
			let mut prompt = String::new();
			if !system.trim().is_empty() {
				prompt.push_str(system.trim());
				prompt.push_str("\n\n");
			}
			for msg in messages {
				let role = if msg.role == "assistant" {
					"Assistant"
				} else {
					"User"
				};
				prompt.push_str(&format!("{role}: {}\n", msg.content));
			}
			prompt.push_str("Assistant:");
			prompt
		}
	}

	fn apply_template(&self, system: &str, messages: &[ChatMessage]) -> Result<String, String> {
		if let Ok(template) = self.model.chat_template(None) {
			let mut chat: Vec<LlamaChatMessage> = Vec::new();
			if !system.trim().is_empty() {
				chat.push(
					LlamaChatMessage::new("system".to_string(), system.to_string())
						.map_err(|e| e.to_string())?,
				);
			}
			for msg in messages {
				let role = if msg.role == "assistant" {
					"assistant"
				} else {
					"user"
				};
				chat.push(
					LlamaChatMessage::new(role.to_string(), msg.content.clone())
						.map_err(|e| e.to_string())?,
				);
			}
			if let Ok(prompt) = self.apply_llama_template(&template, &chat) {
				return Ok(skip_default_thinking(&self.architecture, prompt));
			}
			log::warn!(
				"built-in chat template failed, falling back to manual {} format",
				self.architecture
			);
		}
		Ok(self.manual_prompt(system, messages))
	}

	fn count_tokens(&self, prompt: &str) -> Result<usize, String> {
		Ok(self.tokenize_prompt(prompt).len())
	}

	/// Tokenize an assembled prompt: no BOS added (the template writes its
	/// own), and special-token spellings ARE parsed - the chat scaffolding
	/// depends on it. User and imported text is made safe for that by
	/// neutralize_turn_markers before it is assembled into the prompt.
	fn tokenize_prompt(&self, prompt: &str) -> Vec<LlamaToken> {
		self.model.vocab().tokenize(prompt.as_bytes(), false, true)
	}

	/// Build the final prompt, dropping older middle messages until it fits
	/// `budget` tokens (the window this engine was built for minus the
	/// generation budget, so a larger configured window automatically
	/// truncates less).
	///
	/// `truncate_last` allows the last resort of cutting the final
	/// message's tail. That is right for a chat (one oversized paste) and
	/// wrong for a summary, whose single message ends with the newest
	/// turns and the closing `</t>`: a summary that still does not fit
	/// after its own fit is an error.
	fn build_prompt(
		&self,
		system: &str,
		messages: &[ChatMessage],
		budget: usize,
		truncate_last: bool,
	) -> Result<String, String> {
		// An oversized system prompt (a huge feedback idea) can never be
		// trimmed by dropping turns: say so instead of failing inside the
		// decoder with a cryptic error.
		if self.count_tokens(system)? > budget {
			return Err(
				"This idea is too long for the current context window. Raise it under Settings > AI Models."
					.into(),
			);
		}
		// Drop the oldest user+assistant pair after the opener (never a
		// single message: roles must keep alternating so the chat template
		// keeps applying, and pair-sized steps keep the KV prefix
		// reusable), with hysteresis so following turns fit untrimmed.
		let count = |s: &str| self.count_tokens(s).unwrap_or_else(|_| approx_tokens(s));
		let render = |msgs: &[ChatMessage]| -> String {
			self.apply_template(system, msgs).unwrap_or_default()
		};
		let (fitted, dropped) = crate::llm::fit_chat_turns(messages, budget, &count, &render);
		if dropped > 0 {
			log::info!("dropped {dropped} older turns to fit the context");
		}
		let mut msgs: Vec<ChatMessage> = fitted;
		let mut prompt = self.apply_template(system, &msgs)?;
		let mut n_tokens = self.count_tokens(&prompt)?;
		if n_tokens > budget && !truncate_last {
			return Err(CONTEXT_TOO_SMALL_ERROR.into());
		}

		// Even with only the opening + final message left, one oversized
		// paste can exceed the budget. Hard-truncate the final message
		// (char-boundary safe) so decode succeeds instead of failing with
		// "prompt decode failed" or collapsing the generation cap to ~0.
		while n_tokens > budget {
			let Some(last) = msgs.last_mut() else {
				break;
			};
			if last.content.is_empty() {
				break;
			}
			// Estimate the cut from the overshoot (~4 bytes per token is a
			// safe upper bound) but always make progress.
			let overshoot = n_tokens - budget;
			let target = last
				.content
				.len()
				.saturating_sub(overshoot.saturating_mul(4))
				.max(last.content.len() / 2);
			let truncated = truncate_at_boundary(&last.content, target);
			// The truncation notice must never outweigh the shrink, or this
			// loop stops making progress.
			let mut candidate = format!("{truncated}\n[...truncated to fit the model context]");
			if candidate.len() >= last.content.len() {
				candidate = truncated.to_string();
			}
			if candidate.len() >= last.content.len() {
				break;
			}
			last.content = candidate;
			prompt = self.apply_template(system, &msgs)?;
			n_tokens = self.count_tokens(&prompt)?;
		}
		Ok(prompt)
	}

	/// [`Self::generate_detailed`] in the narrower tuple shape the
	/// endpoint check and the engine tests read: the final text, the prompt token count and how many
	/// transcript turns a summary fit had to drop (0 for chat turns).
	#[allow(clippy::too_many_arguments)]
	pub fn generate(
		&self,
		system: &str,
		messages: &[ChatMessage],
		summary_render: Option<super::SummaryRenderRef<'_>>,
		cancel: &AtomicBool,
		temperature_override: Option<f32>,
		on_chunk: impl FnMut(String),
	) -> Result<(String, usize, usize), String> {
		let outcome = self.generate_detailed(
			system,
			messages,
			summary_render,
			cancel,
			temperature_override,
			on_chunk,
		)?;
		Ok((
			outcome.text,
			outcome.prompt_tokens.unwrap_or(0),
			outcome.dropped_turns,
		))
	}

	/// Run generation, streaming pieces through `on_chunk`. Blocking and
	/// CPU/GPU heavy; run on a dedicated thread. Returns the final text
	/// with the prompt token count, what a summary fit had to drop or
	/// shorten, and why the output ended.
	///
	/// `summary_render` (Some = this is a summary generation) serializes the
	/// fitted conversation into the single summary message: the turns are
	/// fitted to this engine's context BEFORE serialization (see
	/// [`crate::llm::fit_summary_turns`]), so an oversized session loses
	/// its oldest turns instead of having its newest cut off mid-JSON. The
	/// fit measures the whole templated prompt - system prompt and chat
	/// scaffolding included - so what it accepts is what gets decoded.
	///
	/// The prompt is assembled here (the model is Sync); the tokens then
	/// go to the persistent-context worker, and this call blocks in
	/// [`pump_reply`] streaming the worker's chunks back out.
	#[allow(clippy::too_many_arguments)]
	pub fn generate_detailed(
		&self,
		system: &str,
		messages: &[ChatMessage],
		summary_render: Option<super::SummaryRenderRef<'_>>,
		cancel: &AtomicBool,
		temperature_override: Option<f32>,
		mut on_chunk: impl FnMut(String),
	) -> Result<GenerationOutcome, String> {
		let summarize = summary_render.is_some();
		let max_new = if summarize {
			result_token_cap(self.built_ctx)
		} else {
			MAX_NEW_TOKENS_RESPONSE
		};
		let budget = prompt_budget(
			self.built_ctx,
			max_new.saturating_add(think_reserve_for(&self.architecture, self.built_ctx)),
		);
		// User/imported content must never tokenize into control tokens:
		// the pinned llama-cpp-2 tokenizes with parse_special=true and has
		// no special-off API, so neutralize the marker spellings in the
		// content (our own scaffolding is added by the chat template,
		// after this point, and stays intact).
		let system = neutralize_turn_markers(system);
		let as_user_message = |content: &str| {
			vec![ChatMessage {
				role: "user".into(),
				content: neutralize_turn_markers(content),
			}]
		};
		let (messages, dropped_turns, shortened_turns) = match summary_render {
			Some(render) => {
				// Count what will really be decoded: the rendered message
				// inside the chat template, beside the system prompt. Fitting
				// the bare message against the whole budget let the system
				// prompt (which carries the parent idea in a continuation)
				// push the newest turns back out.
				let count = |rendered: &str| {
					self.apply_template(&system, &as_user_message(rendered))
						.and_then(|prompt| self.count_tokens(&prompt))
						.unwrap_or_else(|_| approx_tokens(&system) + approx_tokens(rendered))
				};
				let fit = crate::llm::fit_summary_turns(messages, budget, &count, render)?;
				if fit.shortened > 0 {
					log::warn!(
						"shortened {} oversized turn(s) to fit the summary into the context",
						fit.shortened
					);
				}
				(
					as_user_message(&render(&fit.turns)),
					fit.dropped,
					fit.shortened,
				)
			}
			None => (
				messages
					.iter()
					.map(|m| ChatMessage {
						role: m.role.clone(),
						content: neutralize_turn_markers(&m.content),
					})
					.collect(),
				0,
				0,
			),
		};
		let prompt = self.build_prompt(&system, &messages, budget, !summarize)?;
		let tokens = self.tokenize_prompt(&prompt);
		if tokens.is_empty() {
			return Err(
				"the model produced no tokens for this conversation; please try again".into(),
			);
		}
		// Hand the tokens to the inference worker (the persistent context
		// and its KV cache live there) and relay its reply. `abort` is the
		// worker-visible half of `cancel`: this call's reference cannot
		// cross threads, so pump_reply bridges the two while waiting.
		let abort = Arc::new(AtomicBool::new(false));
		let (reply_tx, reply_rx) = mpsc::channel();
		self.worker.send(GenRequest {
			tokens,
			max_new,
			summarize,
			temperature_override,
			abort: Arc::clone(&abort),
			reply: ReplySender {
				messages: reply_tx,
				pulse: Arc::clone(&self.pulse),
			},
		})?;
		let done = pump_reply(
			reply_rx,
			cancel,
			&abort,
			&self.pulse,
			&mut on_chunk,
			PumpLimits::production(),
		)?;
		if done.stop != StopReason::Complete {
			log::warn!(
				"generation ended before the model finished ({:?}); the text may be cut off",
				done.stop
			);
		}
		Ok(GenerationOutcome {
			text: done.text,
			prompt_tokens: Some(done.n_prompt),
			dropped_turns,
			shortened_turns,
			stop: done.stop,
		})
	}
}

/// The waits [`pump_reply`] enforces; tests inject small ones.
#[derive(Clone, Copy)]
struct PumpLimits {
	/// Longest silence from a worker that has started on the request.
	idle: std::time::Duration,
	/// Longest wait for a cancelled worker to acknowledge.
	cancel_grace: std::time::Duration,
}

impl PumpLimits {
	fn production() -> Self {
		Self {
			idle: std::time::Duration::from_secs(GENERATION_IDLE_TIMEOUT_SECS),
			cancel_grace: CANCEL_GRACE,
		}
	}
}

/// The calling side of one generation: forwards worker chunks to
/// `on_chunk` as they arrive (the UI renders partial text live; nothing
/// is buffered whole) and returns the worker's final result.
///
/// While waiting, the call's `cancel` flag is polled and copied into
/// `abort`, which is what the worker checks - see
/// [`CANCEL_POLL_INTERVAL`]. The worker notices abort between two decode
/// steps and answers with its own "generation cancelled"; the loop
/// waits for that for [`PumpLimits::cancel_grace`] at most (a request
/// the worker has not even started on returns at once), then returns
/// the same error itself.
///
/// The idle timeout lives here too. The worker is inside `llama_decode`
/// while a decode stalls and can check nothing; this side sees that no
/// message arrived. The clock starts with the worker's first message,
/// so a request queued behind another generation is not "stalled"; while
/// it waits, `pulse` stands in for its own messages, so one queued
/// behind a decode that never returns fails too instead of waiting (and
/// holding its caller) for good. On expiry the abort flag is raised - if
/// the decode ever returns, the worker drops the request - and the call
/// fails.
fn pump_reply(
	reply: mpsc::Receiver<WorkerMsg>,
	cancel: &AtomicBool,
	abort: &AtomicBool,
	pulse: &WorkerPulse,
	on_chunk: &mut dyn FnMut(String),
	limits: PumpLimits,
) -> Result<WorkerDone, String> {
	// when the worker last reported anything (None: still queued)
	let mut last_progress: Option<std::time::Instant> = None;
	let mut cancelled_at: Option<std::time::Instant> = None;
	loop {
		// The short timeout keeps the cancel poll running even while the
		// worker is deep in a (chunked) prompt decode and emits nothing.
		match reply.recv_timeout(CANCEL_POLL_INTERVAL) {
			Ok(WorkerMsg::Chunk(piece)) => {
				last_progress = Some(std::time::Instant::now());
				on_chunk(piece);
			}
			Ok(WorkerMsg::Progress) => last_progress = Some(std::time::Instant::now()),
			Ok(WorkerMsg::Done(result)) => return result,
			Err(mpsc::RecvTimeoutError::Timeout) => {}
			// The worker thread died mid-request and its context died
			// with it. Fail instead of hanging; later calls fail at send
			// with "the inference worker is not running".
			Err(mpsc::RecvTimeoutError::Disconnected) => {
				return Err("the inference worker stopped unexpectedly".into());
			}
		}
		if cancel.load(Ordering::Relaxed) {
			abort.store(true, Ordering::Relaxed);
			let since = *cancelled_at.get_or_insert_with(std::time::Instant::now);
			// not started: the worker drops an aborted request as soon as
			// it reaches it, nothing to wait for
			if last_progress.is_none() || since.elapsed() >= limits.cancel_grace {
				return Err("generation cancelled".into());
			}
			continue;
		}
		let silent = last_progress.map_or_else(|| pulse.silent_for(), |at| at.elapsed());
		if silent > limits.idle {
			abort.store(true, Ordering::Relaxed);
			return Err(format!(
				"generation stalled (no progress for {}s)",
				limits.idle.as_secs()
			));
		}
	}
}

/// The inference worker: owns the model and the persistent context,
/// serving requests strictly one at a time in channel order. Exits when
/// every request sender drops - the last `Arc<LocalLlm>` going away -
/// after finishing any in-flight request (see the module doc). Nothing
/// here blocks on anything but the channel, so shutdown is prompt.
///
/// The context is created before the first request is served and the
/// result reported through `ready`: the load waits for it, so a window
/// that cannot be allocated fails the load (see
/// [`LocalLlm::load_with_progress`]).
fn inference_worker(
	model: &LlamaModel,
	backend: &LlamaBackend,
	built_ctx: u32,
	requests: mpsc::Receiver<GenRequest>,
	ready: &mpsc::Sender<Result<(), String>>,
) {
	// The full-window KV allocation happens once per engine, not per
	// call. The context borrows `model`, which is why all of this lives
	// on this thread rather than in LocalLlm. The slot is emptied when a
	// failed decode or a panic leaves the context untrustworthy; the
	// next request then builds a fresh one.
	let mut ctx: Option<LlamaContext> = match new_context(backend, model, built_ctx) {
		Ok(ctx) => {
			let _ = ready.send(Ok(()));
			Some(ctx)
		}
		Err(e) => {
			let _ = ready.send(Err(e.to_string()));
			return;
		}
	};
	// Mirror of the cells the context actually holds (seq 0, positions
	// 0..len) - the prefix the next request reuses. It replaces the old
	// captured-state `GenerationState` and is only ever extended as
	// cells decode, so a cancelled or failed generation leaves an honest
	// prefix behind (the old capture-on-cancel recorded the whole
	// planned prompt even when just part of it had decoded).
	let mut held: Vec<LlamaToken> = Vec::new();
	for req in requests {
		let GenRequest {
			tokens,
			max_new,
			summarize,
			temperature_override,
			abort: cancel,
			reply,
		} = req;
		// A panic must not take the worker down: the engine would stay in
		// its slot looking ready while every later request failed, and
		// re-selecting the same model would not reload it. Catch it, give
		// up the context it happened on, and keep serving.
		let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			generate_on_context(
				model,
				backend,
				built_ctx,
				&mut ctx,
				&mut held,
				&tokens,
				max_new,
				summarize,
				temperature_override,
				&cancel,
				&reply,
			)
		}));
		let result = match outcome {
			Ok(Ok(done)) => Ok(done),
			Ok(Err(failure)) => {
				if failure.reset_context {
					log::warn!(
						"rebuilding the inference context after: {}",
						failure.message
					);
					ctx = None;
					held.clear();
				}
				Err(failure.message)
			}
			Err(_) => {
				log::error!("the inference worker panicked; rebuilding its context");
				ctx = None;
				held.clear();
				Err("the model hit an internal error; please try again".to_string())
			}
		};
		// A dropped receiver (the caller's thread panicked, or it stopped
		// waiting after a cancel) is not an error for the worker: the
		// context is simply done with this request and moves on.
		let _ = reply.send(WorkerMsg::Done(result));
	}
}

/// The persistent inference context. Same shape the per-call context
/// had: the full effective window, prompt-decode-chunk batches, physical
/// cores clamped for generation threads (a small batch pool on macOS,
/// where Metal does the heavy lifting; every core elsewhere).
fn new_context<'m>(
	backend: &LlamaBackend,
	model: &'m LlamaModel,
	n_ctx: u32,
) -> Result<LlamaContext<'m>, llama_cpp_2::LlamaContextLoadError> {
	// CPU threads: llama.cpp defaults to 4, which leaves most of an
	// 8-16 core CPU-only machine idle. Physical cores only (the
	// hyperthreads slow generation down), clamped so an inflated
	// core count cannot spawn an absurd pool.
	let n_threads = num_cpus::get_physical().clamp(1, 32) as i32;
	#[cfg(target_os = "macos")]
	let n_threads_batch = n_threads.min(4);
	#[cfg(not(target_os = "macos"))]
	let n_threads_batch = n_threads;
	let params = LlamaContextParams::default()
		.with_n_ctx(Some(
			NonZeroU32::new(n_ctx).expect("context size is never zero"),
		))
		.with_n_batch(PROMPT_DECODE_CHUNK as u32)
		.with_n_threads(n_threads)
		.with_n_threads_batch(n_threads_batch);
	model.new_context(backend, params)
}

/// Decode + sample one request against the persistent context. This is
/// the worker half of the old `generate()`: KV reuse from the first
/// differing token, chunked prompt decode with cancel and time-ceiling
/// checks between chunks (stalls are caught by the caller, see
/// [`pump_reply`]), the sampling chain, and the think-filtered
/// streaming loop.
/// On cancel the context simply keeps the cells it decoded (`held`
/// records exactly those), so the next request reuses them; a failed
/// decode instead asks the worker to rebuild the context.
#[allow(clippy::too_many_arguments)]
fn generate_on_context<'m>(
	model: &'m LlamaModel,
	backend: &LlamaBackend,
	built_ctx: u32,
	ctx_slot: &mut Option<LlamaContext<'m>>,
	held: &mut Vec<LlamaToken>,
	tokens: &[LlamaToken],
	max_new: u32,
	summarize: bool,
	temperature_override: Option<f32>,
	cancel: &AtomicBool,
	reply: &ReplySender,
) -> Result<WorkerDone, WorkerFailure> {
	let n_prompt = tokens.len();
	// picked up: the caller's idle clock starts now
	let _ = reply.send(WorkerMsg::Progress);
	if cancel.load(Ordering::Relaxed) {
		return Err("generation cancelled".into());
	}
	let ctx = match ctx_slot {
		Some(ctx) => ctx,
		None => {
			// The slot is empty after a failed decode or a panic gave the
			// previous context up. A failed creation leaves it empty, so
			// the next request retries.
			let ctx = new_context(backend, model, built_ctx)
				.map_err(|e| format!("failed to create context: {e}"))?;
			ctx_slot.insert(ctx)
		}
	};
	let _ = reply.send(WorkerMsg::Progress);

	// Reuse the live KV from the first differing token: keep the common
	// prefix (minus its final token, which re-decodes for fresh logits),
	// drop every cell past it, decode only the tail. No shared prefix
	// (or an empty cache) keeps nothing - the equivalent of the fresh
	// context this path used to build, expressed as the same clear from
	// position 0.
	let planned = plan_kv_reuse(held, tokens).unwrap_or(KvReuse { decode_from: 0 });
	// Ok(false) is llama.cpp refusing the removal (and removing nothing):
	// recurrent/hybrid memories such as Qwen3.5's cannot roll back a
	// partial tail. Err is only an out-of-range position. Either way the
	// cells past the split are still there, so decoding from it would be
	// rejected as inconsistent positions: clear everything and decode
	// the whole prompt.
	let removed = ctx.clear_kv_cache_seq(Some(0), Some(planned.decode_from as u32), None);
	let tail_removed = matches!(removed, Ok(true));
	let reuse = planned.after_tail_removal(tail_removed);
	if !tail_removed {
		log::info!(
			"the context could not drop its cells from position {} ({removed:?}); \
			 clearing it and decoding the full prompt",
			planned.decode_from
		);
		ctx.clear_kv_cache();
		held.clear();
	} else if reuse.decode_from > 0 {
		log::info!(
			"reusing KV cache: {} cached tokens, decoding {} new",
			reuse.decode_from,
			n_prompt - reuse.decode_from
		);
	}
	// The mirror now holds the surviving cells - the plan played out
	// through its split with nothing decoded past it yet; the decode
	// loop extends it per chunk so it always reflects decoded reality.
	*held = reuse.mirror_after(held, tokens, reuse.decode_from);
	let decode_from = reuse.decode_from;

	// Absolute backstop across answer + reasoning tokens; can never
	// overflow the context window regardless of prompt length.
	let total_cap = max_new
		.saturating_add(MAX_THINK_TOKENS)
		.min((built_ctx - 1).saturating_sub(tokens.len() as u32));
	let started = std::time::Instant::now();
	let ceiling = generation_time_ceiling(n_prompt - decode_from, total_cap);
	let overdue = || format!("generation timed out after {}s", ceiling.as_secs());

	// Decode the (possibly partial) prompt in chunks: the cancel flag is
	// checked between chunks, and each decoded chunk is reported so the
	// caller's idle timeout can tell a slow prompt from a stalled decode.
	// The KV prefix is already in the context.
	let mut batch = LlamaBatch::new(PROMPT_DECODE_CHUNK, 1);
	for (offset, chunk) in tokens[decode_from..]
		.chunks(PROMPT_DECODE_CHUNK)
		.enumerate()
	{
		if cancel.load(Ordering::Relaxed) {
			return Err("generation cancelled".into());
		}
		if started.elapsed() > ceiling {
			return Err(overdue().into());
		}
		batch.clear();
		for (i, token) in chunk.iter().enumerate() {
			let pos = (decode_from + offset * PROMPT_DECODE_CHUNK + i) as i32;
			let needs_logits = decode_from + offset * PROMPT_DECODE_CHUNK + i + 1 == n_prompt;
			batch
				.add(*token, pos, &[0], needs_logits)
				.map_err(|e| e.to_string())?;
		}
		ctx.decode(&mut batch)
			.map_err(|e| WorkerFailure::decode("prompt decode failed", e))?;
		// the chunk's cells are now live in the context
		held.extend_from_slice(chunk);
		let _ = reply.send(WorkerMsg::Progress);
	}

	// The shared sampling profile (llm::Sampling): penalties and
	// min_p sit ahead of temperature in the chain, per llama.cpp
	// guidance; a temperature override (the malformed-summary retry)
	// wins over the profile's value.
	let sampling = crate::llm::sampling::effective(summarize);
	let temperature = temperature_override.unwrap_or(sampling.temperature);
	let seed = std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.map(|d| d.subsec_nanos())
		.unwrap_or(42);
	let mut sampler = LlamaSampler::chain(
		[
			LlamaSampler::penalties(0, sampling.repeat_last_n, sampling.repeat_penalty, 0.0, 0.0),
			LlamaSampler::top_k(sampling.top_k),
			LlamaSampler::top_p(sampling.top_p, 1),
			LlamaSampler::min_p(sampling.min_p, 1),
			LlamaSampler::temp(temperature),
			LlamaSampler::dist(seed),
		],
		true,
	);

	let vocab = model.vocab();
	let mut decoder = encoding_rs::UTF_8.new_decoder();
	let mut output = String::new();
	let mut think_filter = ThinkFilter::new();
	let mut generated: u32 = 0;
	let mut answer_tokens: u32 = 0;
	let mut pos = tokens.len() as i32;
	// why the loop ended; every break below sets it
	let stop;

	loop {
		if cancel.load(Ordering::Relaxed) {
			return Err("generation cancelled".into());
		}
		if started.elapsed() > ceiling {
			// the backstop, not a stall: keep what was written and say it
			// is incomplete rather than throw a long document away
			if output.trim().is_empty() {
				return Err(overdue().into());
			}
			stop = StopReason::Incomplete;
			break;
		}
		let token = sampler.sample(ctx, -1);
		if vocab.is_eog(token) {
			stop = StopReason::Complete;
			break;
		}
		// a token with no text piece yields no bytes; it is still fed back
		let mut streamed = false;
		let piece = decode_piece(&mut decoder, &vocab.token_to_piece(token, false, None))?;
		if !piece.is_empty() {
			let safe = think_filter.push(&piece);
			if !safe.is_empty() {
				// `output` only ever holds think-stripped text, so every
				// caller (UI stream, stored history, result documents)
				// sees the final response, never reasoning blocks.
				output.push_str(&safe);
				let _ = reply.send(WorkerMsg::Chunk(safe));
				answer_tokens += 1;
				streamed = true;
			}
		}
		if !streamed {
			// a reasoning (or textless) token: still progress
			let _ = reply.send(WorkerMsg::Progress);
		}
		generated += 1;
		if answer_tokens >= max_new || generated >= total_cap {
			stop = StopReason::Length;
			break;
		}

		batch.clear();
		batch
			.add(token, pos, &[0], true)
			.map_err(|e| e.to_string())?;
		ctx.decode(&mut batch)
			.map_err(|e| WorkerFailure::decode("decode failed", e))?;
		held.push(token);
		pos += 1;
	}

	let unfinished_reasoning = think_filter.in_think();
	let tail = think_filter.finish();
	if !tail.is_empty() {
		output.push_str(&tail);
		let _ = reply.send(WorkerMsg::Chunk(tail));
	}

	// An empty reply is a failed generation, as it is for the external
	// engine: the model ended at once, or spent the whole budget inside
	// an unterminated reasoning block. Returning Ok would store an empty
	// assistant message.
	if output.trim().is_empty() {
		return Err(if unfinished_reasoning {
			"the model ran out of room while reasoning and wrote no answer; please try again"
		} else {
			"the model returned an empty reply; please try again"
		}
		.into());
	}

	Ok(WorkerDone {
		text: output,
		n_prompt,
		stop,
	})
}

/// Qwen3.5 reasons in a `<think>` block before every answer unless its
/// chat template is rendered with `enable_thinking=false`, which closes
/// an empty think block right after the assistant opener. llama.cpp's
/// built-in (non-Jinja) template applier knows nothing about that flag,
/// so the empty block is appended here: the interview and synthesis
/// prompts want a direct answer, and minutes of hidden reasoning on a
/// laptop CPU would only delay it. Other architectures pass through
/// unchanged (MiniCPM5 keeps its reasoning; [`ThinkFilter`] hides it).
fn skip_default_thinking(architecture: &str, mut prompt: String) -> String {
	const ASSISTANT_OPEN: &str = "<|im_start|>assistant\n";
	const EMPTY_THINK: &str = "<think>\n\n</think>\n\n";
	if architecture.starts_with("qwen35") && prompt.ends_with(ASSISTANT_OPEN) {
		prompt.push_str(EMPTY_THINK);
	}
	prompt
}

/// Streaming filter that removes `<think>...</think>` reasoning blocks.
/// Thinking models (e.g. MiniCPM5) emit their reasoning before the answer;
/// only the final response should be displayed or stored. Tags can split
/// across token pieces, so the filter buffers until a tag is confirmed.
pub(super) struct ThinkFilter {
	buffer: String,
	in_think: bool,
	/// A think block just closed: whitespace is dropped until the answer's
	/// first visible character, also when it arrives in later pieces.
	skip_whitespace: bool,
	/// Whether any think block was opened.
	saw_think: bool,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

impl ThinkFilter {
	pub(super) fn new() -> Self {
		Self {
			buffer: String::new(),
			in_think: false,
			skip_whitespace: false,
			saw_think: false,
		}
	}

	/// Inside a think block that has not closed (yet).
	pub(super) fn in_think(&self) -> bool {
		self.in_think
	}

	/// Whether the stream carried any reasoning block so far.
	pub(super) fn saw_think(&self) -> bool {
		self.saw_think
	}

	/// Feed one decoded piece; returns whatever is now safe to emit.
	pub(super) fn push(&mut self, piece: &str) -> String {
		self.buffer.push_str(piece);
		let mut out = String::new();
		loop {
			if self.in_think {
				let Some(i) = self.buffer.find(THINK_CLOSE) else {
					// Reasoning so far; keep only a tail large enough to
					// still catch a closing tag split across pieces,
					// floored to a char boundary so a multi-byte
					// character in the reasoning is never split.
					let keep_from = self.buffer.floor_char_boundary(
						self.buffer.len().saturating_sub(THINK_CLOSE.len() - 1),
					);
					self.buffer.drain(..keep_from);
					break;
				};
				self.buffer.drain(..i + THINK_CLOSE.len());
				self.in_think = false;
				// The answer starts after the whitespace following the tag,
				// which usually arrives as a piece of its own.
				self.skip_whitespace = true;
				continue;
			}
			if self.skip_whitespace {
				let ws = self.buffer.len() - self.buffer.trim_start().len();
				self.buffer.drain(..ws);
				if self.buffer.is_empty() {
					break; // nothing but whitespace so far
				}
				self.skip_whitespace = false;
			}
			if let Some(i) = self.buffer.find(THINK_OPEN) {
				out.push_str(&self.buffer[..i]);
				self.buffer.drain(..i + THINK_OPEN.len());
				self.in_think = true;
				self.saw_think = true;
				continue;
			}
			// Hold back a suffix that could be the start of `<think>`; the
			// matched bytes are ASCII, so the split point is a boundary.
			let mut hold = 0;
			for n in 1..=THINK_OPEN.len().min(self.buffer.len()) {
				if THINK_OPEN.as_bytes()[..n] == self.buffer.as_bytes()[self.buffer.len() - n..] {
					hold = n;
					break;
				}
			}
			let emit_end = self.buffer.len() - hold;
			out.push_str(&self.buffer[..emit_end]);
			self.buffer.drain(..emit_end);
			break;
		}
		out
	}

	/// Flush at end of generation. An unterminated think block was all
	/// reasoning; a dangling partial open tag stays as literal text.
	pub(super) fn finish(&mut self) -> String {
		if self.in_think {
			self.buffer.clear();
			String::new()
		} else {
			std::mem::take(&mut self.buffer)
		}
	}
}

/// Unit tests for the request plumbing (the protocol half of the
/// persistent-context engine): these run without a model by scripting
/// the worker's side of the reply channel.
#[cfg(test)]
mod pump_tests {
	use super::{
		pump_reply, PumpLimits, ReplySender, StopReason, WorkerDone, WorkerMsg, WorkerPulse,
	};
	use std::sync::atomic::{AtomicBool, Ordering};
	use std::sync::{mpsc, Arc};
	use std::time::{Duration, Instant};

	/// Blocks up to `secs` waiting for `flag`; a bridging failure then
	/// surfaces through the mock worker's reply instead of a hung test.
	fn await_flag(flag: &Arc<AtomicBool>, secs: u64) -> bool {
		let deadline = Instant::now() + Duration::from_secs(secs);
		while Instant::now() < deadline {
			if flag.load(Ordering::Relaxed) {
				return true;
			}
			std::thread::sleep(Duration::from_millis(2));
		}
		flag.load(Ordering::Relaxed)
	}

	/// Deleting or switching a model frees its memory and its file
	/// mapping only once the inference thread let go of them.
	#[test]
	fn dropping_the_engine_waits_until_its_thread_released_the_model() {
		let model = Arc::new(());
		let held = Arc::clone(&model);
		let (requests, rx) = mpsc::channel::<()>();
		let worker = super::Worker {
			requests: Some(requests),
			thread: std::thread::spawn(move || {
				for () in rx {}
				// freeing a context takes a moment
				std::thread::sleep(Duration::from_millis(100));
				drop(held);
			}),
			exit_wait: Duration::from_secs(30),
		};
		worker.send(()).expect("running");
		drop(worker);
		assert_eq!(Arc::strong_count(&model), 1, "the thread's hold is gone");
	}

	#[test]
	fn a_hung_inference_thread_does_not_hang_the_drop() {
		let (release, hang) = mpsc::channel::<()>();
		let (requests, _rx) = mpsc::channel::<()>();
		let worker = super::Worker {
			requests: Some(requests),
			thread: std::thread::spawn(move || {
				let _ = hang.recv();
			}),
			exit_wait: Duration::from_millis(50),
		};
		let started = Instant::now();
		drop(worker);
		assert!(started.elapsed() < Duration::from_secs(10));
		drop(release);
	}

	#[test]
	fn chunks_stream_through_in_order_before_the_result() {
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			for piece in ["He", "llo", " wor", "ld"] {
				tx.send(WorkerMsg::Chunk(piece.to_string())).unwrap();
				std::thread::sleep(Duration::from_millis(5));
			}
			tx.send(WorkerMsg::Done(Ok(WorkerDone {
				text: "Hello world".into(),
				n_prompt: 7,
				stop: StopReason::Length,
			})))
			.unwrap();
		});
		let mut seen = Vec::new();
		let mut on_chunk = |piece: String| seen.push(piece);
		let done = pump_reply(
			rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&WorkerPulse::default(),
			&mut on_chunk,
			PumpLimits::production(),
		)
		.expect("the worker's result flows back");
		assert_eq!(seen, ["He", "llo", " wor", "ld"], "chunks arrive in order");
		assert_eq!(done.text, "Hello world");
		assert_eq!(done.n_prompt, 7);
		assert_eq!(done.stop, StopReason::Length, "the stop reason flows back");
	}

	fn limits(idle_ms: u64, grace_ms: u64) -> PumpLimits {
		PumpLimits {
			idle: Duration::from_millis(idle_ms),
			cancel_grace: Duration::from_millis(grace_ms),
		}
	}

	#[test]
	fn a_worker_that_stops_reporting_progress_is_a_stall() {
		// the worker picked the request up, decoded one chunk and then
		// hangs inside a decode that never returns: it can check nothing
		// itself, so the waiting side must end the call - and raise abort
		// for the case the decode does come back
		let (tx, rx) = mpsc::channel();
		let abort = AtomicBool::new(false);
		tx.send(WorkerMsg::Progress).unwrap();
		tx.send(WorkerMsg::Progress).unwrap();
		let started = Instant::now();
		let err = pump_reply(
			rx,
			&AtomicBool::new(false),
			&abort,
			&WorkerPulse::default(),
			&mut |_| {},
			limits(150, 5_000),
		)
		.expect_err("silence past the idle timeout fails the call");
		assert!(err.contains("stalled"), "unexpected: {err}");
		assert!(started.elapsed() < Duration::from_secs(3));
		assert!(abort.load(Ordering::Relaxed), "the worker is told to stop");
		drop(tx);
	}

	#[test]
	fn progress_reports_keep_a_slow_generation_alive() {
		// a long prompt decode and hidden reasoning produce no text for
		// far longer than the idle timeout, but report progress throughout
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			for _ in 0..12 {
				tx.send(WorkerMsg::Progress).unwrap();
				std::thread::sleep(Duration::from_millis(50));
			}
			tx.send(WorkerMsg::Done(Ok(WorkerDone {
				text: "done".into(),
				n_prompt: 1,
				stop: StopReason::Complete,
			})))
			.unwrap();
		});
		let done = pump_reply(
			rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&WorkerPulse::default(),
			&mut |_| {},
			limits(300, 5_000),
		)
		.expect("600 ms of reported progress is not a 300 ms stall");
		assert_eq!(done.text, "done");
	}

	#[test]
	fn a_queued_request_is_not_a_stall() {
		// nothing arrives while another generation holds the worker: the
		// idle clock only starts with the worker's first message
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			std::thread::sleep(Duration::from_millis(500));
			tx.send(WorkerMsg::Done(Ok(WorkerDone {
				text: "late".into(),
				n_prompt: 1,
				stop: StopReason::Complete,
			})))
			.unwrap();
		});
		let done = pump_reply(
			rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&WorkerPulse::default(),
			&mut |_| {},
			limits(100, 5_000),
		)
		.expect("waiting in the queue is not stalling");
		assert_eq!(done.text, "late");
	}

	#[test]
	fn a_request_queued_behind_a_stuck_worker_fails_as_stalled() {
		// the first request is inside a decode that never returns
		let pulse = Arc::new(WorkerPulse::default());
		let (first_tx, first_rx) = mpsc::channel();
		let stuck = ReplySender {
			messages: first_tx,
			pulse: Arc::clone(&pulse),
		};
		stuck.send(WorkerMsg::Progress).unwrap();
		pump_reply(
			first_rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&pulse,
			&mut |_| {},
			limits(150, 5_000),
		)
		.expect_err("the first request stalls");

		// the next one never gets a message of its own. The held sender
		// answers late, so a missing timeout fails the test, not hangs it
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			std::thread::sleep(Duration::from_secs(3));
			let _ = tx.send(WorkerMsg::Done(Err("never timed out".into())));
		});
		let abort = AtomicBool::new(false);
		let err = pump_reply(
			rx,
			&AtomicBool::new(false),
			&abort,
			&pulse,
			&mut |_| {},
			limits(150, 5_000),
		)
		.expect_err("the queued request cannot be served either");
		assert!(err.contains("stalled"), "unexpected: {err}");
		assert!(
			abort.load(Ordering::Relaxed),
			"the worker drops the request if the decode ever returns"
		);
	}

	#[test]
	fn a_request_queued_behind_a_working_generation_keeps_waiting() {
		// the generation ahead reports progress for far longer than the
		// idle timeout, answers, and only then is this request served
		let pulse = Arc::new(WorkerPulse::default());
		let (ahead_tx, _ahead_rx) = mpsc::channel();
		let ahead = ReplySender {
			messages: ahead_tx,
			pulse: Arc::clone(&pulse),
		};
		ahead.send(WorkerMsg::Progress).unwrap();
		let (tx, rx) = mpsc::channel();
		std::thread::spawn(move || {
			for _ in 0..12 {
				ahead.send(WorkerMsg::Progress).unwrap();
				std::thread::sleep(Duration::from_millis(50));
			}
			ahead
				.send(WorkerMsg::Done(Err("generation cancelled".into())))
				.unwrap();
			// an idle worker is not a silent one
			std::thread::sleep(Duration::from_millis(500));
			tx.send(WorkerMsg::Done(Ok(WorkerDone {
				text: "next".into(),
				n_prompt: 1,
				stop: StopReason::Complete,
			})))
			.unwrap();
		});
		let done = pump_reply(
			rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&pulse,
			&mut |_| {},
			limits(300, 5_000),
		)
		.expect("a busy worker is not a stuck one");
		assert_eq!(done.text, "next");
	}

	#[test]
	fn a_cancel_returns_after_the_grace_even_if_the_worker_never_answers() {
		// the worker is stuck in a decode: the cancelled call must not
		// wait for it forever
		let (tx, rx) = mpsc::channel();
		let abort = AtomicBool::new(false);
		tx.send(WorkerMsg::Progress).unwrap();
		let started = Instant::now();
		let err = pump_reply(
			rx,
			&AtomicBool::new(true),
			&abort,
			&WorkerPulse::default(),
			&mut |_| {},
			limits(60_000, 200),
		)
		.expect_err("a cancelled call is an error");
		assert_eq!(err, "generation cancelled");
		assert!(
			started.elapsed() >= Duration::from_millis(200),
			"the grace is honored"
		);
		assert!(started.elapsed() < Duration::from_secs(3));
		assert!(abort.load(Ordering::Relaxed));
		drop(tx);
	}

	#[test]
	fn a_cancel_seen_on_a_chunk_bridges_into_abort() {
		// cancel is already set: the first arriving chunk must raise the
		// abort flag the worker polls, and the worker's outcome (here the
		// cancellation error) must flow back unchanged
		let (tx, rx) = mpsc::channel();
		let abort = Arc::new(AtomicBool::new(false));
		let worker_abort = Arc::clone(&abort);
		std::thread::spawn(move || {
			tx.send(WorkerMsg::Chunk("x".into())).unwrap();
			let observed = await_flag(&worker_abort, 5);
			tx.send(WorkerMsg::Done(Err(if observed {
				"generation cancelled".to_string()
			} else {
				"abort was never set".to_string()
			})))
			.unwrap();
		});
		let err = pump_reply(
			rx,
			&AtomicBool::new(true),
			&abort,
			&WorkerPulse::default(),
			&mut |_| {},
			PumpLimits::production(),
		)
		.expect_err("a cancelled call returns the worker's error");
		assert_eq!(err, "generation cancelled");
	}

	#[test]
	fn a_cancel_seen_while_nothing_arrives_bridges_into_abort() {
		// the worker is mid prompt-decode and sends no text: the poll
		// timeout arm is what notices cancel
		let (tx, rx) = mpsc::channel();
		let abort = Arc::new(AtomicBool::new(false));
		let worker_abort = Arc::clone(&abort);
		std::thread::spawn(move || {
			// picked up, then silent inside a decode
			tx.send(WorkerMsg::Progress).unwrap();
			let observed = await_flag(&worker_abort, 5);
			tx.send(WorkerMsg::Done(Err(if observed {
				"generation cancelled".to_string()
			} else {
				"abort was never set".to_string()
			})))
			.unwrap();
		});
		let err = pump_reply(
			rx,
			&AtomicBool::new(true),
			&abort,
			&WorkerPulse::default(),
			&mut |_| {},
			PumpLimits::production(),
		)
		.expect_err("a cancelled call returns the worker's error");
		assert_eq!(err, "generation cancelled");
	}

	#[test]
	fn a_cancelled_request_the_worker_has_not_started_returns_at_once() {
		// queued behind another generation: there is nothing to wait for,
		// the worker drops an aborted request when it reaches it
		let (tx, rx) = mpsc::channel::<WorkerMsg>();
		let abort = AtomicBool::new(false);
		let started = Instant::now();
		let err = pump_reply(
			rx,
			&AtomicBool::new(true),
			&abort,
			&WorkerPulse::default(),
			&mut |_| {},
			PumpLimits::production(),
		)
		.expect_err("a cancelled call is an error");
		assert_eq!(err, "generation cancelled");
		assert!(started.elapsed() < Duration::from_secs(2));
		assert!(abort.load(Ordering::Relaxed));
		drop(tx);
	}

	#[test]
	fn a_dead_worker_fails_the_call_instead_of_hanging() {
		let (tx, rx) = mpsc::channel();
		drop(tx);
		let err = pump_reply(
			rx,
			&AtomicBool::new(false),
			&AtomicBool::new(false),
			&WorkerPulse::default(),
			&mut |_| {},
			PumpLimits::production(),
		)
		.expect_err("a dropped reply channel is an error");
		assert!(err.contains("worker"), "the error names the worker: {err}");
	}
}

#[cfg(test)]
mod thinking_tests {
	use super::skip_default_thinking;

	const CHATML: &str = "<|im_start|>user\nhi<|im_end|>\n<|im_start|>assistant\n";

	#[test]
	fn qwen35_prompts_close_an_empty_think_block() {
		assert_eq!(
			skip_default_thinking("qwen35", CHATML.to_string()),
			format!("{CHATML}<think>\n\n</think>\n\n")
		);
	}

	#[test]
	fn other_architectures_keep_their_prompt() {
		// MiniCPM5 and the Gemma models reason (or not) as they were built
		for arch in ["minicpm", "gemma4", "qwen3"] {
			assert_eq!(skip_default_thinking(arch, CHATML.to_string()), CHATML);
		}
	}

	#[test]
	fn a_prompt_without_an_open_assistant_turn_is_untouched() {
		let prompt = "<|im_start|>user\nhi<|im_end|>\n".to_string();
		assert_eq!(skip_default_thinking("qwen35", prompt.clone()), prompt);
	}
}
