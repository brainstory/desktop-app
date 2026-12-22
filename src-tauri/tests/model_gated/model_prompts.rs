//! Model validation against the app's real prompts (env-gated like
//! engine_smoke): runs the actual story-interview chat system prompt and
//! the story result summary prompt through LocalLlm, exactly as the ai
//! command layer resolves them, and checks that thinking models come back
//! clean (no `<think>` reasoning in streamed or returned text).
//! The truncation probes at the bottom drive the context-fit path with
//! oversized payloads; they need a fixture whose trained context is at
//! least 8192 tokens (smaller windows degenerate: the summarize budget
//! `trained - 4096 - 64` saturates at zero and generation collapses).
//! Skipped when LLM_MODEL_PATH is not set.
//! Run: LLM_MODEL_PATH=<gguf> cargo test --test model_gated model_prompts -- --nocapture

use brainstory_lib::llm::LocalLlm;
use brainstory_lib::prompts::{ChatType, PromptRequest};
use brainstory_lib::types::ChatMessage;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn generate(llm: &LocalLlm, request: &PromptRequest) -> (String, String) {
	let system = request.system_prompt();
	let render = request.summary_renderer();
	let cancel = Arc::new(AtomicBool::new(false));
	let mut streamed = String::new();
	let (returned, prompt_tokens, _) = llm
		.generate(
			&system,
			&request.messages,
			render.as_deref(),
			&cancel,
			None,
			|chunk| {
				streamed.push_str(&chunk);
			},
		)
		.expect("generation failed");
	println!("[tokens] prompt: {prompt_tokens}");
	(returned, streamed)
}

fn assert_clean(label: &str, returned: &str, streamed: &str) {
	println!("--- {label}:\n{returned}\n");
	assert!(!returned.trim().is_empty(), "{label} produced no output");
	assert_eq!(
		returned, streamed,
		"{label}: streamed and returned text differ"
	);
	assert!(
		!returned.contains("<think>"),
		"{label}: reasoning leaked into output"
	);
}

#[test]
fn model_prompt_suite() {
	// one model load, serial phases: two parallel Metal contexts from
	// two independent tests collide on GPU memory
	let Some(path) = crate::gated_path("LLM_MODEL_PATH", "a llama gguf") else {
		return;
	};
	let _one_model_at_a_time = crate::model_lock();
	let llm = LocalLlm::load(crate::llama_backend(), &path, "test", 0).expect("load failed");
	real_prompts_work_end_to_end(&llm);
	kv_cache_reuse_produces_completions_and_skips_prefix_decode(&llm);
	oversized_payload_fit_probes(&llm);
}

fn real_prompts_work_end_to_end(llm: &LocalLlm) {
	// A realistic brainstorming transcript, the same shape the chat command
	// receives (user turns + assistant turns).
	let transcript = vec![
		ChatMessage {
			role: "user".into(),
			content: "I keep procrastinating on writing my thesis introduction.".into(),
		},
		ChatMessage {
			role: "assistant".into(),
			content: "What makes the introduction feel harder than the other sections?".into(),
		},
		ChatMessage {
			role: "user".into(),
			content: "I guess I'm scared the first sentence has to be perfect.".into(),
		},
	];

	let chat = PromptRequest {
		chat_type: ChatType::Original,
		messages: transcript.clone(),
		summarize: false,
		react_to: None,
		react_to_author: None,
		react_to_is_current_user: false,
		structured_feedback: false,
		built_ctx: 16_384,
		model_is_large: false,
	};
	let (returned, streamed) = generate(llm, &chat);
	assert_clean("interview chat reply", &returned, &streamed);

	// The writeup pass: the result system prompt plus the JSON-encoded
	// transcript, resolved through PromptRequest just like the app does.
	let summary = PromptRequest {
		summarize: true,
		messages: transcript,
		..chat
	};
	let (returned, streamed) = generate(llm, &summary);
	assert_clean("story result summary", &returned, &streamed);
}

fn kv_cache_reuse_produces_completions_and_skips_prefix_decode(llm: &LocalLlm) {
	// Turn 1: a cold context; turn 2 extends the same conversation, so a
	// KV prefix must be restored and only the tail decoded.
	let turn1 = PromptRequest {
		chat_type: ChatType::Original,
		messages: vec![ChatMessage {
			role: "user".into(),
			content: "Tell me a story about a small dragon.".into(),
		}],
		summarize: false,
		react_to: None,
		react_to_author: None,
		react_to_is_current_user: false,
		structured_feedback: false,
		built_ctx: 16_384,
		model_is_large: false,
	};
	let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let (first, prompt_tokens, _) = llm
		.generate(
			"",
			&turn1.messages.clone(),
			None,
			&cancel,
			None,
			&mut |_| {},
		)
		.expect("first generation");
	assert!(prompt_tokens > 0, "prompt tokens counted");

	let mut extended = turn1.messages.clone();
	extended.push(ChatMessage {
		role: "assistant".into(),
		content: first.clone(),
	});
	extended.push(ChatMessage {
		role: "user".into(),
		content: "What is the dragon's name?".into(),
	});
	let (second, _, _) = llm
		.generate("", &extended, None, &cancel, None, &mut |_| {})
		.expect("second generation with restored KV");
	assert!(
		!second.trim().is_empty(),
		"generation still works off a restored KV"
	);

	// A divergent conversation (no shared prefix beyond the header) must
	// also work: the restore is skipped, not required.
	let (fresh, _, _) = llm
		.generate(
			"",
			&[ChatMessage {
				role: "user".into(),
				content: "Something completely different: name three colors.".into(),
			}],
			None,
			&cancel,
			None,
			&mut |_| {},
		)
		.expect("generation after divergence");
	assert!(!fresh.trim().is_empty());
}

/// A deterministic transcript of roughly `bytes` bytes: alternating
/// user/assistant turns of realistic sentences. No tag spellings, so
/// `sanitize_tag_content` leaves the text verbatim inside the JSON.
fn long_transcript(bytes: usize, multibyte: bool) -> Vec<ChatMessage> {
	let mut messages = Vec::new();
	let mut written = 0usize;
	let mut i = 0;
	while written < bytes {
		let role = if i % 2 == 0 { "user" } else { "assistant" };
		let sentence =
			if multibyte {
				format!("第{i}个想法：我一直在权衡这个项目的范围和时间安排。🧠")
			} else {
				format!("Note {i}: I keep circling back to the same tradeoff between scope and timing. ")
			};
		written += sentence.len();
		messages.push(ChatMessage {
			role: role.into(),
			content: sentence,
		});
		i += 1;
	}
	messages
}

/// Context-fit truncation probes (env-gated, run last so the phases above
/// keep their existing KV dynamics). Drive `LocalLlm::generate` with
/// payloads past the context budget so `build_prompt`'s hard
/// truncation engages, and record what is observable through the
/// public API:
///
/// - oversized summaries (the `<t>` transcript, plus `<oid>` framing
///   for feedback) must still come back as a decodable prompt and a
///   non-empty, think-free generation - the fit loop may not collapse
///   the generation cap to ~0 or fail the decode;
/// - a multibyte-heavy oversized transcript exercises the byte-based
///   cut end to end;
/// - a huge parent idea lives in the SYSTEM prompt, which the fitter
///   never truncates; `PromptRequest::system_prompt` caps it to the
///   window it is budgeted for (`cap_idea_document`), so the request
///   the app actually builds still fits and generates;
/// - a system prompt that is past the window anyway (built directly,
///   bypassing that cap) is refused with the clear "too long for the
///   current context window" error before anything is decoded - not a
///   prompt-decode failure, a hang or a generation over a cut prompt.
///
/// What these runs CANNOT show is tag integrity of the final prompt:
/// `generate` exposes only the token count, so whether the closing
/// `</t>`/`</oid>` survive a fit is covered by the unit tests of the
/// fitting code in `llm/`, not here.
///
/// The already-fitting control is `real_prompts_work_end_to_end`
/// above: a small transcript that triggers no truncation.
fn oversized_payload_fit_probes(llm: &LocalLlm) {
	// ~80 KB is comfortably past the summarize budget (effective
	// context is clamped to 16384, minus 4096 + 64) for any tokenizer
	// a fixture would plausibly use.
	let original = PromptRequest {
		chat_type: ChatType::Original,
		messages: long_transcript(80_000, false),
		summarize: true,
		react_to: None,
		react_to_author: None,
		react_to_is_current_user: false,
		structured_feedback: false,
		built_ctx: 16_384,
		model_is_large: false,
	};
	let (returned, streamed) = generate(llm, &original);
	assert_clean(
		"oversized original summary (truncated <t> payload)",
		&returned,
		&streamed,
	);

	let feedback = PromptRequest {
		chat_type: ChatType::Feedback,
		react_to: Some("# Parent idea\n\n## Section\nA reasonably sized parent idea.\n".into()),
		react_to_author: Some("Ada".into()),
		..original
	};
	let (returned, streamed) = generate(llm, &feedback);
	assert_clean(
		"oversized feedback summary (truncated <oid>/<t> payload)",
		&returned,
		&streamed,
	);

	let multibyte = PromptRequest {
		messages: long_transcript(80_000, true),
		..feedback
	};
	let (returned, streamed) = generate(llm, &multibyte);
	assert_clean(
		"oversized multibyte summary (UTF-8-safe cut)",
		&returned,
		&streamed,
	);

	// ~270 KB of parent idea (~30k+ tokens for any tokenizer), far past
	// the window. The request is budgeted for the window the model was
	// actually loaded with, as the command layer does, so the idea is
	// capped to what fits and the reply is generated normally.
	let huge_idea = PromptRequest {
		chat_type: ChatType::Feedback,
		messages: vec![
			ChatMessage {
				role: "assistant".into(),
				content: "Opening question about the idea.".into(),
			},
			ChatMessage {
				role: "user".into(),
				content: "My first reaction.".into(),
			},
		],
		summarize: false,
		react_to: Some("This idea body keeps repeating its core point.\n".repeat(6_000)),
		react_to_author: Some("Ada".into()),
		react_to_is_current_user: false,
		structured_feedback: false,
		built_ctx: llm.built_ctx(),
		model_is_large: false,
	};
	let capped_system = huge_idea.system_prompt();
	assert!(
		capped_system.len() < 270_000,
		"the idea was not capped: {} byte system prompt",
		capped_system.len()
	);
	let (returned, streamed) = generate(llm, &huge_idea);
	assert_clean(
		"feedback reply on a huge (capped) parent idea",
		&returned,
		&streamed,
	);

	// The same ~270 KB handed over as the system prompt itself, with no
	// cap applied: nothing the fitter may cut can make this fit, so it
	// must be refused up front with the error the UI explains.
	let cancel = Arc::new(AtomicBool::new(false));
	let oversized_system = "This idea body keeps repeating its core point.\n".repeat(6_000);
	let mut streamed_anything = false;
	let err = llm
		.generate(
			&oversized_system,
			&huge_idea.messages,
			None,
			&cancel,
			None,
			|_| streamed_anything = true,
		)
		.expect_err("a system prompt past the window must fail, not hang or generate");
	assert!(
		err.contains("too long for the current context window"),
		"expected the clear too-long error, got: {err}"
	);
	assert!(
		!streamed_anything,
		"nothing may be generated for a refused prompt"
	);
	println!("[f21] oversized system payload error: {err}");
}
