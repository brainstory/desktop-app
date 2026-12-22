//! The generation engines: the local llama.cpp engine (see [`local`]) and
//! the OpenAI-compatible external transport (see [`external`]), plus the
//! shared context/budget helpers both sides and the loader agree on.

pub const DEFAULT_N_CTX: u32 = 16384;
/// Chat replies are one or two sentences plus a question (the
/// interview prompt): 256 keeps a runaway small model from writing a
/// wall of text that then poisons the next prompt.
pub const MAX_NEW_TOKENS_RESPONSE: u32 = 256;
/// The result-document budget at the default window; the budget a
/// generation actually uses scales with its window, see
/// [`result_token_cap`].
pub const MAX_NEW_TOKENS_RESULT: u32 = 4096;

/// Tokens a result document may use in a `n_ctx` window: a quarter of
/// the window, so a small window keeps room for the transcript (a fixed
/// 4096 left an 8k endpoint under half its window for the prompt, and
/// none at all after a half-window retry) and a large one lets a long
/// session's document finish instead of stopping mid-sentence. Equals
/// [`MAX_NEW_TOKENS_RESULT`] at the default window.
pub fn result_token_cap(n_ctx: u32) -> u32 {
	(n_ctx / 4).clamp(1_024, 8_192)
}

/// The least prompt room a generation is attempted with. Below this the
/// fixed parts (system prompt, attached document) have crowded out the
/// conversation, and the request is refused with
/// [`CONTEXT_TOO_SMALL_ERROR`] instead of being sent hollowed out.
pub const MIN_PROMPT_BUDGET_TOKENS: usize = 256;

/// The error for a conversation that cannot be fitted into the context
/// window without emptying it.
pub const CONTEXT_TOO_SMALL_ERROR: &str =
	"This conversation is too long for the current context window. Raise it under Settings > AI Models.";

/// Why a generation stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
	/// The model ended its answer.
	Complete,
	/// The output budget ran out: the text is cut off.
	Length,
	/// The generation ended without the model finishing and without
	/// hitting the output budget (the time ceiling locally; an external
	/// stream that closed with neither a finish reason nor `[DONE]`).
	Incomplete,
}

/// Everything one engine call produced. [`LocalLlm::generate_detailed`]
/// and [`ExternalLlm::generate_detailed`] return it; the tuple-returning
/// `generate` wrappers carry less, for callers that only need the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationOutcome {
	pub text: String,
	/// Prompt token count (None when the backend reports none, as with
	/// external endpoints).
	pub prompt_tokens: Option<usize>,
	/// Transcript turns the summary fit left out.
	pub dropped_turns: usize,
	/// Transcript turns the summary fit had to shorten (each carries a
	/// `[message shortened]` marker for the model).
	pub shortened_turns: usize,
	/// Why the output ended; anything but `Complete` means the text may
	/// be cut off.
	pub stop: StopReason,
}

/// The context window a load actually uses: the app default when the
/// requested setting is 0 (or absent), otherwise the request - always
/// clamped to what the model was trained for, so a small-trained-context
/// model is never run with a silently-degrading oversized window. A
/// model whose trained context is unknown (None) keeps the default.
/// Pure, so the loader's already-loaded check and the engine build can
/// never disagree about the window.
pub fn effective_ctx_for(requested: u32, trained: Option<u32>) -> u32 {
	let requested = if requested == 0 {
		DEFAULT_N_CTX
	} else {
		requested
	};
	match trained {
		Some(trained) => requested.min(trained).max(1),
		None => DEFAULT_N_CTX,
	}
}

/// Tokens of room the assembled prompt may occupy in a `n_ctx` window:
/// the window minus the generation budget and a small margin. Extracted
/// pure so the truncation budget provably derives from (and scales
/// with) the effective context; see [`LocalLlm::build_prompt`].
fn prompt_budget(n_ctx: u32, max_new_tokens: u32) -> usize {
	(n_ctx as usize).saturating_sub(max_new_tokens as usize + 64)
}

/// Prompt room of an interview reply in a `n_ctx` window, whichever
/// engine writes it: what is left after the reply and the larger of the
/// two engines' reasoning reserves. The document attached to an
/// interview is capped against this
/// ([`crate::prompts::PromptRequest::system_prompt`]), so the engines'
/// own fits always find room beside it.
pub(crate) fn interview_prompt_budget(n_ctx: u32) -> usize {
	let reasoning = external::reasoning_allowance(n_ctx).max(local::max_think_reserve(n_ctx));
	prompt_budget(n_ctx, MAX_NEW_TOKENS_RESPONSE.saturating_add(reasoning))
}

/// Break control-token-shaped sequences so tokenizing the text with
/// parse_special=true can never turn user/imported content into turn
/// boundaries or header control tokens: Gemma 2/3 "<start_of_turn>" /
/// "<end_of_turn>", the "<bos>"/"<eos>" sequence tokens, every "<|..."
/// opener (Gemma 4 "<|turn>", ChatML "<|im_start|>", Llama 3
/// "<|eot_id|>") and every "...|>" closer (Gemma 4 "<turn|>"), the
/// Llama/SentencePiece "<s>"/"</s>" sequence tokens (MiniCPM5 is
/// Llama-style) and the "<think>"/"</think>" reasoning markers.
/// The single place content is neutralized: generate() applies it to the
/// system prompt and every message before any template (built-in or
/// manual) adds the real markers. The inserted backslash keeps the text
/// readable.
pub fn neutralize_turn_markers(content: &str) -> String {
	content
		.replace("<start_of_turn>", "<\\start_of_turn>")
		.replace("<end_of_turn>", "<\\end_of_turn>")
		.replace("<bos>", "<\\bos>")
		.replace("<eos>", "<\\eos>")
		.replace("<s>", "<\\s>")
		.replace("</s>", "<\\/s>")
		.replace("<think>", "<\\think>")
		.replace("</think>", "<\\/think>")
		.replace("<|", "<\\|")
		.replace("|>", "\\|>")
}

/// Sampling parameters for one generation: the local sampler chain and
/// the external request body are built from the same values, so the two
/// engines behave alike. Overridable at runtime via
/// `<app data>/prompts/sampling.json`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sampling {
	pub temperature: f32,
	pub top_k: i32,
	pub top_p: f32,
	pub min_p: f32,
	pub repeat_penalty: f32,
	pub repeat_last_n: i32,
}

impl Sampling {
	/// The production defaults: livelier for interview replies, more
	/// deterministic for result documents.
	pub fn for_request(summarize: bool) -> Sampling {
		if summarize {
			Sampling {
				temperature: 0.35,
				top_k: 40,
				top_p: 0.9,
				min_p: 0.05,
				repeat_penalty: 1.05,
				repeat_last_n: 256,
			}
		} else {
			Sampling {
				temperature: 0.7,
				top_k: 64,
				top_p: 0.95,
				min_p: 0.05,
				repeat_penalty: 1.1,
				repeat_last_n: 64,
			}
		}
	}
}

/// Context window assumed for an external endpoint until the user
/// configures one (see the AI settings): a sane default for local
/// OpenAI-compatible servers (Ollama, LM Studio).
pub const DEFAULT_EXT_CTX: u32 = 8192;

/// What a generation command returns. Every field is always present on
/// the wire; `structured_result` is null unless the feedback second
/// pass produced its document.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub struct GenerationResult {
	pub response: String,
	/// prompt token count (0 when the backend reports none, as with
	/// external endpoints)
	#[ts(type = "number")]
	pub request_message_tokens: usize,
	/// word count of the submitted conversation
	#[ts(type = "number")]
	pub request_word_count: usize,
	/// the structured feedback document, when one was requested and built
	#[ts(type = "unknown")]
	pub structured_result: Option<serde_json::Value>,
	/// the conversation was longer than the model's context: the oldest
	/// turns were left out of the summary generation, or single messages
	/// were cut short
	pub truncated: bool,
	/// how many transcript turns the summary fit dropped
	#[ts(type = "number")]
	pub dropped_turns: usize,
	/// how many messages the summary fit had to cut short
	#[ts(type = "number")]
	pub shortened_turns: usize,
	/// the model stopped before it had finished `response` (the output
	/// budget, the time ceiling or a dropped stream): its end may be
	/// missing
	pub incomplete: bool,
	/// the feedback idea document was shortened for the context window
	pub idea_truncated: bool,
}

/// Serializes the (fitted) transcript turns into the single summary
/// message the model sees. Owned form (crosses into blocking tasks).
pub type SummaryRender = Arc<dyn Fn(&[ChatMessage]) -> String + Send + Sync>;

/// Borrowed form of [`SummaryRender`].
pub type SummaryRenderRef<'a> = &'a (dyn Fn(&[ChatMessage]) -> String + Send + Sync);

/// Token estimate for engines that cannot tokenize (external endpoints):
/// ~3 UTF-8 bytes per token plus a small constant, deliberately
/// conservative (overestimating trims a little early, which is safe).
/// Bytes, not characters: English runs ~4 bytes per token, while CJK
/// text costs about a token per (3-byte) character - counting
/// characters underestimated it threefold. Matches the bytes/3 rule the
/// idea caps in [`crate::prompts`] use.
pub fn approx_tokens(text: &str) -> usize {
	text.len() / 3 + 8
}

/// Fit an interview (chat) prompt into the context: drop the OLDEST
/// user+assistant pair after the opening message - one pair at a time,
/// so roles keep alternating and the chat template keeps applying -
/// with hysteresis (once trimming starts, trim to 85% of the budget so
/// several following turns fit without re-trimming, and the KV prefix
/// stays reusable). Pure; `count` measures a rendered prompt, `render`
/// applies the chat template to a message list.
pub fn fit_chat_turns(
	turns: &[ChatMessage],
	budget_tokens: usize,
	count: &dyn Fn(&str) -> usize,
	render: &dyn Fn(&[ChatMessage]) -> String,
) -> (Vec<ChatMessage>, usize) {
	let mut fitted: Vec<ChatMessage> = turns.to_vec();
	let mut dropped = 0usize;
	let hysteresis_target = budget_tokens.saturating_mul(85) / 100;
	let mut trimming = false;
	loop {
		let n_tokens = count(&render(&fitted));
		let limit = if trimming {
			hysteresis_target
		} else {
			budget_tokens
		};
		if n_tokens <= limit || fitted.len() <= 3 {
			break;
		}
		fitted.drain(1..3);
		dropped += 2;
		trimming = true;
	}
	(fitted, dropped)
}

/// The placeholder that stands in for the dropped turns of a fitted
/// summary transcript.
pub const OMITTED_TURNS_MARKER: &str = "[earlier turns omitted]";
/// Appended to a turn the summary fit had to cut short, so the model
/// knows the text does not end there.
const SHORTENED_MARKER: &str = " [message shortened]";
/// A turn is never shortened below this many bytes: past that point
/// the transcript is being emptied, not fitted, and the fit fails.
const MIN_SHORTENED_TURN_BYTES: usize = 256;

/// A summary transcript fitted to the context, see [`fit_summary_turns`].
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryFit {
	pub turns: Vec<ChatMessage>,
	/// How many real transcript turns were left out.
	pub dropped: usize,
	/// How many turns were cut short (each ends with a marker).
	pub shortened: usize,
}

/// Fit a conversation for summary generation: summaries serialize the
/// whole transcript into ONE user message, so a raw byte-truncation of
/// that message would cut off the END - the newest turns, where the
/// conclusions are - and leave unclosed JSON. Instead, drop the oldest
/// user+assistant pair(s) after the opening message (always keeping the
/// last 4 messages), with a single `[earlier turns omitted]` placeholder
/// right after the opener standing in for everything dropped. If even
/// the minimal subset overflows (one giant paste), shorten the longest
/// turn's content at a char boundary and mark it `[message shortened]` -
/// the JSON around the transcript stays well-formed.
///
/// A turn is never shortened below [`MIN_SHORTENED_TURN_BYTES`]: when
/// the budget cannot be met without emptying the conversation (the
/// fixed part of the message alone is too large) the fit fails with
/// [`CONTEXT_TOO_SMALL_ERROR`] rather than hand the model a transcript
/// with nothing in it.
///
/// Pure and deterministic: `count` measures a rendered prompt's tokens,
/// `render` serializes a subset of turns into the message the model
/// sees.
pub fn fit_summary_turns(
	turns: &[ChatMessage],
	budget_tokens: usize,
	count: &dyn Fn(&str) -> usize,
	render: &dyn Fn(&[ChatMessage]) -> String,
) -> Result<SummaryFit, String> {
	let mut fitted: Vec<ChatMessage> = turns.to_vec();
	let mut dropped = 0usize;
	let mut marker_inserted = false;
	// indices of shortened turns; stable, because shortening only starts
	// once nothing more can be dropped
	let mut shortened: Vec<usize> = Vec::new();

	loop {
		let current = count(&render(&fitted));
		if current <= budget_tokens {
			break;
		}
		// the omission marker (index 1 once present) is not a turn
		let first_droppable = 1 + usize::from(marker_inserted);
		let real_turns = fitted.len() - usize::from(marker_inserted);
		if real_turns >= 6 {
			// Drop the oldest pairs after the opener (and after the marker,
			// which stays put), never eating into the last 4 messages. The
			// step size is estimated from the real overshoot (aiming ~10%
			// under the budget) so a long transcript converges in a few
			// re-renders instead of one pair per full render; the loop
			// condition re-verifies with the real count, so a bad estimate
			// only costs a step.
			let per_message = (current as f64 / fitted.len() as f64).max(1.0);
			let target_tokens = (budget_tokens as f64 * 0.9).max(1.0);
			let excess = ((current as f64 - target_tokens) / per_message).ceil() as usize;
			let droppable = real_turns - 4;
			let pairs = (excess / 2).clamp(1, droppable / 2);
			fitted.drain(first_droppable..first_droppable + pairs * 2);
			dropped += pairs * 2;
			if !marker_inserted {
				fitted.insert(
					1,
					ChatMessage {
						role: "assistant".into(),
						content: OMITTED_TURNS_MARKER.into(),
					},
				);
				marker_inserted = true;
			}
			continue;
		}
		// Even the minimal subset can overflow. Shorten the longest turn
		// (the JSON around it stays intact, so the model still sees a
		// closed <t>[...]</t> and the newest turns), measured without the
		// marker an earlier pass appended.
		let text_len = |idx: usize, message: &ChatMessage| {
			if shortened.contains(&idx) {
				message.content.len() - SHORTENED_MARKER.len()
			} else {
				message.content.len()
			}
		};
		let longest = fitted
			.iter()
			.enumerate()
			.filter(|(idx, m)| !(marker_inserted && *idx == 1) && text_len(*idx, m) > 0)
			.map(|(idx, m)| (idx, text_len(idx, m)))
			.max_by_key(|(_, len)| *len);
		let Some((idx, original)) = longest.filter(|(_, len)| *len > MIN_SHORTENED_TURN_BYTES)
		else {
			return Err(CONTEXT_TOO_SMALL_ERROR.into());
		};
		let target = (original / 2).max(MIN_SHORTENED_TURN_BYTES);
		let kept = external::truncate_at_boundary(&fitted[idx].content[..original], target);
		fitted[idx].content = format!("{}{SHORTENED_MARKER}", kept.trim_end());
		if !shortened.contains(&idx) {
			shortened.push(idx);
		}
	}

	Ok(SummaryFit {
		turns: fitted,
		dropped,
		shortened: shortened.len(),
	})
}

mod external;
mod local;
pub mod sampling;

use std::sync::Arc;

use crate::types::ChatMessage;
pub(crate) use external::read_body_capped;
pub use external::{ExternalLlm, MODERATION_ERROR};
pub use local::LocalLlm;

#[cfg(test)]
mod fit_chat_tests {
	use super::fit_chat_turns;
	use crate::types::ChatMessage;

	fn alternating(pairs: usize) -> Vec<ChatMessage> {
		let mut all = vec![ChatMessage {
			role: "assistant".into(),
			content: "opener question".into(),
		}];
		for i in 0..pairs {
			all.push(ChatMessage {
				role: "user".into(),
				content: format!("answer {i} {}", "words ".repeat(50)),
			});
			all.push(ChatMessage {
				role: "assistant".into(),
				content: format!("question {i} {}", "more ".repeat(50)),
			});
		}
		all
	}

	fn fake_count(s: &str) -> usize {
		s.chars().count() / 4
	}

	fn render(msgs: &[ChatMessage]) -> String {
		msgs.iter()
			.map(|m| format!("[{}] {}\n", m.role, m.content))
			.collect()
	}

	#[test]
	fn a_short_chat_passes_through_unchanged() {
		let input = alternating(2);
		let (fitted, dropped) = fit_chat_turns(&input, usize::MAX, &fake_count, &render);
		assert_eq!(dropped, 0);
		assert_eq!(fitted, input);
	}

	#[test]
	fn trimming_keeps_alternation_the_opener_and_hysteresis() {
		let input = alternating(200);
		let budget = 2_000;
		let (fitted, dropped) = fit_chat_turns(&input, budget, &fake_count, &render);
		assert!(dropped > 0);
		assert!(dropped % 2 == 0, "pairs are dropped, never single messages");
		// the opener survives
		assert_eq!(fitted[0].content, "opener question");
		// roles strictly alternate
		for pair in fitted.windows(2) {
			assert_ne!(pair[0].role, pair[1].role, "roles must keep alternating");
		}
		// hysteresis: the result lands at or under 85% of the budget
		let n = fake_count(&render(&fitted));
		assert!(n <= budget * 85 / 100, "{n} vs {}", budget * 85 / 100);
	}

	#[test]
	fn the_last_three_messages_are_never_dropped() {
		let input = alternating(300);
		let (fitted, dropped) = fit_chat_turns(&input, 1, &fake_count, &render);
		assert!(dropped > 0);
		assert_eq!(fitted.len(), 3, "opener plus the final pair");
	}
}

#[cfg(test)]
mod fit_summary_tests {
	use super::{approx_tokens, fit_summary_turns};
	use crate::types::ChatMessage;

	fn turns(count: usize) -> Vec<ChatMessage> {
		let mut all = vec![ChatMessage {
			role: "assistant".into(),
			content: "Tell me about what you've been meaning to start.".into(),
		}];
		for i in 0..count {
			all.push(ChatMessage {
				role: "user".into(),
				content: format!("answer number {i} with some words to count"),
			});
			all.push(ChatMessage {
				role: "assistant".into(),
				content: format!("question {i}: and what then?"),
			});
		}
		all
	}

	/// The plan's fake counter: chars / 4.
	fn fake_count(s: &str) -> usize {
		s.chars().count() / 4
	}

	/// The plan's fake renderer: the summary shape, simplified - JSON
	/// inside <t>...</t> so tests can assert the output stays parseable.
	fn render(turns: &[ChatMessage]) -> String {
		let json = serde_json::to_string(turns).unwrap_or_else(|_| "[]".into());
		format!("<t>{json}</t>")
	}

	#[test]
	fn a_short_transcript_passes_through_unchanged() {
		let input = turns(2);
		let fit = fit_summary_turns(&input, usize::MAX, &fake_count, &render).expect("fits");
		assert_eq!(fit.dropped, 0);
		assert_eq!(fit.shortened, 0);
		assert_eq!(fit.turns, input);
	}

	#[test]
	fn an_oversized_transcript_keeps_the_opener_and_the_newest_turns() {
		// ~10k answers: far beyond a 20k-"token" budget under chars/4
		let mut input = turns(10_000);
		let last_user = format!("the final answer {}", 9_999);
		input.last_mut().unwrap().content = last_user.clone();
		let opener = input[0].content.clone();

		let fit = fit_summary_turns(&input, 20_000, &fake_count, &render).expect("fits");
		let (fitted, dropped) = (fit.turns, fit.dropped);
		assert!(dropped > 0, "an oversized transcript must drop turns");
		assert_eq!(fit.shortened, 0, "dropping was enough");

		let rendered = render(&fitted);
		// well-formed: the JSON inside <t></t> parses, the newest user
		// message and the opener survive
		let inner = rendered
			.strip_prefix("<t>")
			.and_then(|s| s.strip_suffix("</t>"))
			.expect("closed <t>...</t>");
		let parsed: Vec<ChatMessage> =
			serde_json::from_str(inner).expect("the transcript JSON stays parseable");
		assert!(parsed.iter().any(|m| m.content == last_user));
		assert!(parsed.iter().any(|m| m.content == opener));
		// exactly one omission marker, right after the opener
		let markers = parsed
			.iter()
			.filter(|m| m.content == "[earlier turns omitted]")
			.count();
		assert_eq!(markers, 1, "turns were dropped: exactly one marker");
		assert_eq!(parsed[1].content, "[earlier turns omitted]");
		assert_eq!(parsed[1].role, "assistant");
		// the count is of real turns: what is missing from the input
		assert_eq!(dropped, input.len() - (parsed.len() - 1));
		// the fit respects the budget
		assert!(fake_count(&rendered) <= 20_000);
		// determinism: the same input fits to the same output
		let again = fit_summary_turns(&input, 20_000, &fake_count, &render).expect("fits");
		assert_eq!(again.turns, fitted);
		assert_eq!(again.dropped, dropped);
	}

	#[test]
	fn a_second_trimming_pass_keeps_the_marker_and_counts_only_real_turns() {
		// short old turns, long new ones: the step estimate (an average
		// over all turns) undershoots, so the fit needs several passes -
		// the later ones used to drain the marker itself and count it
		let mut input = turns(60);
		let len = input.len();
		for message in &mut input[len - 40..] {
			message.content = format!("{} {}", message.content, "long ".repeat(200));
		}
		let passes = std::cell::Cell::new(0usize);
		let counting = |s: &str| {
			passes.set(passes.get() + 1);
			fake_count(s)
		};
		let budget = 8_000;
		let fit = fit_summary_turns(&input, budget, &counting, &render).expect("fits");
		assert!(
			passes.get() > 2,
			"the fixture must need a second trimming pass, took {} counts",
			passes.get()
		);
		let markers: Vec<usize> = fit
			.turns
			.iter()
			.enumerate()
			.filter(|(_, m)| m.content == "[earlier turns omitted]")
			.map(|(i, _)| i)
			.collect();
		assert_eq!(markers, [1], "one marker, right after the opener");
		assert_eq!(fit.turns[0], input[0], "the opener survives");
		assert_eq!(
			fit.dropped,
			input.len() - (fit.turns.len() - 1),
			"dropped counts real turns, not the marker"
		);
		// what follows the marker is the untouched tail of the input, so
		// the roles line up exactly as they did
		assert_eq!(
			&fit.turns[2..],
			&input[input.len() - (fit.turns.len() - 2)..]
		);
		assert!(fake_count(&render(&fit.turns)) <= budget);
	}

	#[test]
	fn a_single_giant_message_is_shrunk_at_a_char_boundary_not_the_json() {
		// 4 turns only (nothing droppable) with one giant paste
		let mut input = turns(1);
		input[1].content = "x".repeat(400_000);
		let fit = fit_summary_turns(&input, 1_000, &fake_count, &render).expect("fits");
		assert_eq!(fit.dropped, 0, "nothing was dropped - only shrunk");
		// the loss is reported and marked for the model, once
		assert_eq!(fit.shortened, 1);
		assert!(fit.turns[1].content.starts_with("xxxx"));
		assert!(fit.turns[1].content.ends_with(" [message shortened]"));
		assert_eq!(
			fit.turns[1].content.matches("[message shortened]").count(),
			1
		);
		assert_eq!(fit.turns[0], input[0], "the other turns are untouched");
		assert_eq!(fit.turns[2..], input[2..]);
		let rendered = render(&fit.turns);
		let inner = rendered
			.strip_prefix("<t>")
			.and_then(|s| s.strip_suffix("</t>"))
			.expect("closed <t>...</t>");
		serde_json::from_str::<Vec<ChatMessage>>(inner).expect("JSON stays parseable");
		assert!(
			fake_count(&rendered) <= 1_000,
			"the shrunk render fits the budget"
		);
	}

	#[test]
	fn a_budget_the_fixed_part_already_exceeds_fails_instead_of_emptying_the_turns() {
		// the renderer carries a large fixed part (an attached document):
		// shrinking the turns can never reach the budget. The fit used to
		// halve every turn down to "" and hand the model that.
		let fixed = "d".repeat(40_000);
		let with_document =
			|turns: &[ChatMessage]| format!("<oid>{fixed}</oid>\n{}", render(turns));
		let input = turns(3);
		let err = fit_summary_turns(&input, 4_000, &fake_count, &with_document)
			.expect_err("nothing the fit may cut gets under the budget");
		assert_eq!(err, super::CONTEXT_TOO_SMALL_ERROR);
		// a zero budget (the output budget ate the whole window) likewise
		let err = fit_summary_turns(&input, 0, &fake_count, &render).expect_err("no room");
		assert_eq!(err, super::CONTEXT_TOO_SMALL_ERROR);
	}

	#[test]
	fn shortening_never_cuts_a_turn_below_the_floor() {
		// two long turns and a budget that needs both cut: whatever comes
		// back still holds real text from every turn
		let mut input = turns(1);
		input[1].content = "a".repeat(20_000);
		input[2].content = "b".repeat(20_000);
		let fit = fit_summary_turns(&input, 600, &fake_count, &render).expect("fits");
		assert_eq!(fit.shortened, 2);
		for turn in &fit.turns {
			assert!(!turn.content.trim().is_empty(), "no turn is emptied");
		}
		assert!(fit.turns[1].content.len() >= 256);
		assert!(fit.turns[2].content.len() >= 256);
		assert!(fake_count(&render(&fit.turns)) <= 600);
	}

	#[test]
	fn approx_tokens_is_conservative() {
		assert_eq!(approx_tokens(""), 8);
		// 300 chars -> ~100 tokens + 8
		assert_eq!(approx_tokens(&"a".repeat(300)), 108);
	}

	#[test]
	fn approx_tokens_does_not_undercount_non_latin_scripts() {
		// CJK costs about a token per character; counting characters / 3
		// put 300 of them at 108 tokens
		assert_eq!(approx_tokens(&"日".repeat(300)), 308);
		assert_eq!(approx_tokens(&"한".repeat(300)), 308);
		// Thai (3 bytes) and Cyrillic (2 bytes) land well above chars / 3
		assert_eq!(approx_tokens(&"ก".repeat(300)), 308);
		assert_eq!(approx_tokens(&"я".repeat(300)), 208);
	}
}

#[cfg(test)]
mod tests {
	use super::{external::read_body_capped, local::ThinkFilter};

	/// Serve raw bytes as an HTTP response on a loopback listener; the
	/// socket stays open until dropped so slow/never-ending bodies can
	/// be simulated.
	fn serve_raw(response: Vec<u8>) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				use std::io::{Read, Write};
				let mut buf = [0u8; 4096];
				let _ = sock.read(&mut buf); // drain the request head
				let _ = sock.write_all(&response);
				let _ = sock.flush();
				// hold the connection open so the body has no stream end
				std::thread::sleep(std::time::Duration::from_millis(1_500));
			}
		});
		format!("http://{addr}/")
	}

	#[tokio::test]
	async fn read_body_capped_stops_at_the_cap() {
		// ~300 KB via chunked encoding, never completed by the server
		let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
		for _ in 0..300 {
			raw.extend_from_slice(b"1000\r\n");
			raw.extend_from_slice(&vec![b'a'; 4096]);
			raw.extend_from_slice(b"\r\n");
		}
		let url = serve_raw(raw);
		let response = reqwest::Client::new().get(&url).send().await.expect("send");
		let body = read_body_capped(response, 64 * 1024, 10, 10).await;
		assert_eq!(body.len(), 64 * 1024, "reading stops exactly at the cap");
	}

	#[tokio::test]
	async fn read_body_capped_returns_what_arrived_before_the_deadline() {
		// one complete chunk, then the stream never continues
		let url =
			serve_raw(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n".to_vec());
		let response = reqwest::Client::new().get(&url).send().await.expect("send");
		let started = std::time::Instant::now();
		let body = read_body_capped(response, 64 * 1024, 1, 10).await;
		assert!(
			started.elapsed() < std::time::Duration::from_secs(5),
			"the deadline must end the read"
		);
		assert_eq!(body, "x", "bytes that arrived before the deadline are kept");
	}

	#[tokio::test]
	async fn read_body_capped_enforces_an_overall_deadline() {
		// a byte every 100 ms: never idle long enough for the idle
		// timeout, and it would keep going for ~20 s
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				use std::io::{Read, Write};
				let mut buf = [0u8; 4096];
				let _ = sock.read(&mut buf);
				let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n");
				for _ in 0..200 {
					if sock.write_all(b"1\r\nx\r\n").is_err() {
						break;
					}
					let _ = sock.flush();
					std::thread::sleep(std::time::Duration::from_millis(100));
				}
			}
		});
		let response = reqwest::Client::new()
			.get(format!("http://{addr}/"))
			.send()
			.await
			.expect("send");
		let started = std::time::Instant::now();
		let body = read_body_capped(response, 64 * 1024, 5, 1).await;
		assert!(
			started.elapsed() < std::time::Duration::from_secs(4),
			"the overall deadline must end a trickling read, took {:?}",
			started.elapsed()
		);
		assert!(!body.is_empty(), "what arrived before the deadline is kept");
		assert!(body.chars().all(|c| c == 'x'));
	}

	#[tokio::test]
	async fn read_body_capped_accepts_a_body_exactly_at_the_cap() {
		// a valid body that is exactly `cap` bytes must arrive whole
		let url = serve_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec());
		let response = reqwest::Client::new().get(&url).send().await.expect("send");
		let body = read_body_capped(response, 10, 5, 5).await;
		assert_eq!(body, "0123456789", "a body exactly at the cap is valid");
	}

	#[test]
	fn consume_sse_event_accepts_non_streaming_completions() {
		// a server that ignored stream:true replies with one data event
		// carrying choices[0].message.content
		let event = "data: {\"choices\":[{\"message\":{\"content\":\"hello there\"}}]}";
		let mut state = super::external::SseState::new(None);
		let mut chunks = Vec::new();
		let done = super::external::consume_sse_event(
			event,
			&mut state,
			&mut |c| chunks.push(c),
			super::external::MAX_OUTPUT_BYTES,
		)
		.expect("parse");
		assert!(!done, "no [DONE] marker yet");
		assert_eq!(state.output, "hello there");
		assert_eq!(chunks, vec!["hello there".to_string()]);
	}

	#[test]
	fn decode_piece_reassembles_characters_split_across_tokens() {
		let mut decoder = encoding_rs::UTF_8.new_decoder();
		// a 4-byte character
		let emoji = "🧠".as_bytes();
		// the first token carries half the character: nothing to emit yet
		assert_eq!(
			super::local::decode_piece(&mut decoder, &emoji[..2]).unwrap(),
			""
		);
		// the next token completes it, plus plain text
		let mut rest = emoji[2..].to_vec();
		rest.extend_from_slice(b" ok");
		assert_eq!(
			super::local::decode_piece(&mut decoder, &rest).unwrap(),
			"🧠 ok"
		);
		// a token with no text piece decodes to nothing
		assert_eq!(super::local::decode_piece(&mut decoder, &[]).unwrap(), "");
	}

	#[test]
	fn neutralize_turn_markers_escapes_all_chat_specials() {
		let f = super::neutralize_turn_markers;
		// Gemma 2/3 turn markers
		assert_eq!(
			f("<start_of_turn>model"),
			"<\\start_of_turn>model",
			"gemma opener broken"
		);
		assert_eq!(f("user<end_of_turn>"), "user<\\end_of_turn>");
		// Gemma 4 (the default catalog models): `<|name>` opens a turn and
		// `<name|>` closes it, so both halves must be broken
		assert_eq!(f("<|turn>model\nhi"), "<\\|turn>model\nhi");
		assert_eq!(f("hi<turn|>"), "hi<turn\\|>");
		assert_eq!(f("<|channel>x<channel|>"), "<\\|channel>x<channel\\|>");
		// ChatML / Llama 3 header style specials (`<|...|>`)
		assert_eq!(f("<|im_start|>system"), "<\\|im_start\\|>system");
		assert_eq!(f("<|eot_id|>"), "<\\|eot_id\\|>");
		// sequence control tokens
		assert_eq!(f("<bos>x<eos>"), "<\\bos>x<\\eos>");
		// Llama/SentencePiece sequence tokens and the reasoning markers
		assert_eq!(f("a</s><s>b"), "a<\\/s><\\s>b");
		assert_eq!(f("<think>x</think>"), "<\\think>x<\\/think>");
		for raw in ["<s>", "</s>", "<think>", "</think>"] {
			assert!(!f(raw).contains(raw), "{raw:?} survived");
		}
		// longer tags that merely start alike are ordinary text
		assert_eq!(f("<span>x</span> <strong>"), "<span>x</span> <strong>");
		for raw in ["<|turn>", "<turn|>", "<|im_start|>", "<|eot_id|>", "a<||>b"] {
			let out = f(raw);
			// every closer must be escaped (`\|>`), no opener may survive
			assert!(
				!out.contains("<|") && !out.replace("\\|>", "").contains("|>"),
				"{raw:?} -> {out:?} still holds a special-token spelling"
			);
		}
		// plain text (including ordinary tags the prompts rely on) is kept
		assert_eq!(
			f("<idea author=\"x\">plain</idea>"),
			"<idea author=\"x\">plain</idea>"
		);
		assert_eq!(f("math: 5 < 10 > 2"), "math: 5 < 10 > 2");
	}

	#[test]
	fn kv_reuse_decodes_only_the_new_tail_of_a_grown_prompt() {
		use super::local::plan_kv_reuse;
		// cache = last prompt + the reply generated after it; the next
		// prompt repeats that history and appends a new user turn
		let cached = [1, 2, 3, 40, 41];
		let prompt = [1, 2, 3, 40, 41, 7, 8];
		let plan = plan_kv_reuse(&cached, &prompt).expect("shared prefix");
		assert_eq!(plan.decode_from, 5);
		assert_eq!(plan.mirror_after(&cached, &prompt, prompt.len()), prompt);

		// the reply was re-templated differently: reuse stops at the split
		let prompt = [1, 2, 3, 9, 9];
		let plan = plan_kv_reuse(&cached, &prompt).expect("shared prefix");
		assert_eq!(plan.decode_from, 3);
		assert_eq!(plan.mirror_after(&cached, &prompt, prompt.len()), prompt);
	}

	#[test]
	fn kv_reuse_of_an_exact_repeat_records_each_prompt_token_once() {
		use super::local::plan_kv_reuse;
		// the same prompt again (a retry, or a cache that ends exactly at
		// the prompt): the final token re-decodes for fresh logits, so its
		// cell is dropped and must not stay recorded alongside the re-decode
		let prompt = [1, 2, 3, 4];
		for cached in [&[1, 2, 3, 4][..], &[1, 2, 3, 4, 50, 51][..]] {
			let plan = plan_kv_reuse(cached, &prompt).expect("shared prefix");
			assert_eq!(plan.decode_from, 3, "the last token decodes again");
			assert_eq!(
				plan.mirror_after(cached, &prompt, prompt.len()),
				prompt,
				"cache bookkeeping must match the cells actually held"
			);
		}
		// a one-token prompt still decodes its token
		let plan = plan_kv_reuse(&[1, 2], &[1]).expect("shared prefix");
		assert_eq!(plan.decode_from, 0);
		assert_eq!(plan.mirror_after(&[1, 2], &[1], 1), [1]);
	}

	#[test]
	fn a_cancelled_decode_leaves_an_honest_prefix_for_the_next_plan() {
		use super::local::plan_kv_reuse;
		// the persistent context holds [1, 2]; the request's prompt grows
		// from there, but its tail decode is cancelled partway
		let prompt = [1, 2, 3, 4, 5, 6, 7, 8];
		let plan = plan_kv_reuse(&[1, 2], &prompt).expect("shared prefix");
		// only positions up to 5 decoded: the mirror (which the worker
		// extends per decoded chunk) must record exactly those cells - the
		// old state-capture path recorded the whole planned prompt, so the
		// next restore would attend over a gap of undecoded cells
		let held = plan.mirror_after(&[1, 2], &prompt, 5);
		assert_eq!(held, [1, 2, 3, 4, 5]);
		// the retry plans against the honest prefix: it decodes the true
		// remaining tail, not just the final token
		let retry = plan_kv_reuse(&held, &prompt).expect("shared prefix");
		assert_eq!(retry.decode_from, 5);
	}

	#[test]
	fn a_refused_tail_removal_falls_back_to_a_full_decode() {
		use super::local::plan_kv_reuse;
		// the next prompt shares a prefix with the cache but diverges
		// inside it (Qwen3.5's empty think block is not part of history)
		let cached = [1, 2, 3, 40, 41];
		let prompt = [1, 2, 3, 9, 9, 9];
		let plan = plan_kv_reuse(&cached, &prompt).expect("shared prefix");
		assert_eq!(plan.decode_from, 3);
		// the memory dropped its tail: decode from the split
		assert_eq!(plan.after_tail_removal(true), plan);
		// a hybrid/recurrent memory refused and removed nothing: the
		// context is cleared, so nothing is kept and everything decodes
		let full = plan.after_tail_removal(false);
		assert_eq!(full.decode_from, 0);
		let no_cells: [i32; 0] = [];
		assert_eq!(
			full.mirror_after(&no_cells, &prompt, prompt.len()),
			prompt,
			"the mirror restarts from the cleared context"
		);
	}

	#[test]
	fn the_time_ceiling_grows_with_the_work() {
		use super::local::generation_time_ceiling;
		let secs = |prompt, cap| generation_time_ceiling(prompt, cap).as_secs();
		assert_eq!(secs(0, 0), 900, "the floor");
		// a max-length summary on the default window: reading ~12k prompt
		// tokens at 4 tokens/s and writing 4096 + 4096 at 1 token/s fits
		assert!(secs(12_224, 8_192) >= 12_224 / 4 + 8_192);
		assert!(secs(12_224, 8_192) > secs(500, 256));
	}

	#[test]
	fn reasoning_models_get_prompt_room_reserved_for_their_reasoning() {
		use super::local::think_reserve_for;
		// Gemma does not reason; Qwen3.5 prompts skip the think block
		assert_eq!(think_reserve_for("gemma4", 16_384), 0);
		assert_eq!(think_reserve_for("qwen35", 16_384), 0);
		// everything else may: an eighth of the window, capped
		assert_eq!(think_reserve_for("minicpm", 16_384), 2_048);
		assert_eq!(think_reserve_for("llama", 131_072), 4_096);
		assert_eq!(think_reserve_for("", 4_096), 512);
	}

	#[test]
	fn kv_reuse_is_skipped_for_divergent_prompts() {
		use super::local::plan_kv_reuse;
		assert_eq!(plan_kv_reuse(&[1, 2, 3], &[7, 2, 3]), None);
		assert_eq!(plan_kv_reuse::<i32>(&[], &[1, 2]), None);
	}

	fn run(pieces: &[&str]) -> String {
		let mut filter = ThinkFilter::new();
		let mut out = String::new();
		for piece in pieces {
			out.push_str(&filter.push(piece));
		}
		out.push_str(&filter.finish());
		out
	}

	#[test]
	fn plain_text_passes_through() {
		assert_eq!(run(&["hello ", "world"]), "hello world");
	}

	#[test]
	fn leading_think_block_is_stripped() {
		assert_eq!(run(&["<think>\nplan\n</think>\n\nHello!"]), "Hello!");
	}

	#[test]
	fn whitespace_after_the_think_block_is_dropped_across_pieces() {
		// the newlines after </think> arrive as their own token(s): the
		// reply must still start at its first visible character
		assert_eq!(
			run(&["<think>", "\n", "hm", "\n", "</think>", "\n\n", "Hello"]),
			"Hello"
		);
		assert_eq!(
			run(&["<think>x</think>", "\n", " \n", "\tHi", " there\n"]),
			"Hi there\n"
		);
		// only the whitespace right after the block goes; later whitespace
		// is content
		assert_eq!(run(&["<think>x</think>\n", "a", "\n\n", "b"]), "a\n\nb");
	}

	#[test]
	fn the_filter_reports_reasoning() {
		let mut filter = ThinkFilter::new();
		assert!(!filter.saw_think() && !filter.in_think());
		filter.push("<think>still going");
		assert!(filter.saw_think() && filter.in_think());
		filter.push("</think>done");
		assert!(filter.saw_think() && !filter.in_think());
	}

	#[test]
	fn tags_split_across_pieces() {
		assert_eq!(
			run(&["<th", "ink>reasoning</thi", "nk>ans", "wer"]),
			"answer"
		);
	}

	#[test]
	fn unterminated_think_is_dropped() {
		assert_eq!(run(&["<think>half a thought, genera"]), "");
	}

	#[test]
	fn a_multibyte_reasoning_tail_never_splits_a_character() {
		// reasoning longer than the kept tail drains the buffer at a
		// byte offset that lands inside a three-byte character: the
		// floor must keep the remainder valid UTF-8, and the closing
		// tag still has to be recognized afterwards
		let long_reasoning = "日".repeat(200);
		assert_eq!(
			run(&["<think>", &long_reasoning, "</think>answer"]),
			"answer"
		);
	}

	#[test]
	fn partial_open_tag_stays_literal() {
		assert_eq!(run(&["a < b", " and c"]), "a < b and c");
	}

	#[test]
	fn think_mid_answer_is_stripped() {
		assert_eq!(
			run(&["Wait. <think>reconsider</think> Done."]),
			"Wait. Done."
		);
	}

	#[test]
	fn truncate_body_never_splits_a_character() {
		use super::external::truncate_body;
		// byte 300 lands inside this multi-byte snowman
		let body = "☃".repeat(120); // 360 bytes
		let truncated = truncate_body(&body);
		assert!(truncated.ends_with("..."));
		assert!(truncated.is_char_boundary(truncated.len() - 3));
		assert_eq!(truncate_body("short"), "short");
	}

	#[test]
	fn truncate_at_boundary_respects_utf8() {
		use super::external::truncate_at_boundary;
		let s = "héllo wörld"; // multi-byte é, ö
		let cut = truncate_at_boundary(s, 4);
		assert!(s.starts_with(cut));
		assert!(cut.is_char_boundary(cut.len()));
		assert_eq!(truncate_at_boundary(s, 100), s);
	}

	#[test]
	fn effective_ctx_resolves_the_requested_window_against_the_trained_one() {
		use super::{effective_ctx_for, DEFAULT_N_CTX};
		// no request: the app default
		assert_eq!(effective_ctx_for(0, None), DEFAULT_N_CTX);
		assert_eq!(effective_ctx_for(0, Some(131072)), DEFAULT_N_CTX);
		// a model trained below the default clamps the default down
		assert_eq!(effective_ctx_for(0, Some(8192)), 8192);
		// an unknown trained context keeps the default regardless of the ask
		assert_eq!(effective_ctx_for(65536, None), DEFAULT_N_CTX);
		// an explicit request wins up to the trained window...
		assert_eq!(effective_ctx_for(32768, Some(131072)), 32768);
		assert_eq!(effective_ctx_for(131072, Some(131072)), 131072);
		// ...and clamps to it beyond
		assert_eq!(effective_ctx_for(131072, Some(65536)), 65536);
		// a degenerate zero trained value must never yield a zero context
		// (load filters those out; the pure fn stays safe for any input)
		assert_eq!(effective_ctx_for(8192, Some(0)), 1);
	}

	#[test]
	fn the_result_budget_scales_with_the_window() {
		use super::{prompt_budget, result_token_cap, DEFAULT_N_CTX, MAX_NEW_TOKENS_RESULT};
		// unchanged at the default window
		assert_eq!(result_token_cap(DEFAULT_N_CTX), MAX_NEW_TOKENS_RESULT);
		// a long session on a large window can finish its document
		assert_eq!(result_token_cap(32_768), 8_192);
		assert_eq!(result_token_cap(131_072), 8_192);
		// a small window keeps most of itself for the prompt - also after
		// an external endpoint's half-window retry (8192 -> 4096), where a
		// fixed 4096 left a prompt budget of zero
		assert_eq!(result_token_cap(8_192), 2_048);
		assert_eq!(result_token_cap(4_096), 1_024);
		assert!(prompt_budget(4_096, result_token_cap(4_096)) > 2_500);
		assert_eq!(
			result_token_cap(1_024),
			1_024,
			"never below a usable document"
		);
	}

	#[test]
	fn the_truncation_budget_scales_with_the_effective_context() {
		use super::{effective_ctx_for, prompt_budget, DEFAULT_N_CTX, MAX_NEW_TOKENS_RESULT};
		let at_default = prompt_budget(effective_ctx_for(0, Some(131072)), MAX_NEW_TOKENS_RESULT);
		assert_eq!(
			at_default,
			(DEFAULT_N_CTX - MAX_NEW_TOKENS_RESULT - 64) as usize
		);
		let at_64k = prompt_budget(
			effective_ctx_for(65536, Some(131072)),
			MAX_NEW_TOKENS_RESULT,
		);
		assert_eq!(at_64k, (65536 - MAX_NEW_TOKENS_RESULT - 64) as usize);
		assert!(
			at_64k > at_default,
			"a larger setting shrinks what gets truncated"
		);
	}
}
