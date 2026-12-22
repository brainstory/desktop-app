import { normalizeApiError } from "./helpers";
import { isGenerationCancelled } from "./chat";

/** What kind of failure an error is, so callers can branch without
 * re-matching strings. */
export type ErrorKind =
	| "llm-missing"
	| "stt-missing"
	| "model-missing"
	| "model-loading"
	| "load-cancelled"
	| "cancelled"
	| "external-endpoint"
	| "external-speech"
	| "speech-permission"
	| "no-audio"
	| "out-of-memory"
	| "model-file-bad"
	| "context-too-large"
	| "db-locked"
	| "unknown";

export interface DescribedError {
	kind: ErrorKind;
	message: string;
	action?: string;
}

/** What providers say when a prompt does not fit their window. The same
 * phrases as src-tauri/src/llm/external.rs is_context_overflow; the IPC
 * contract test checks that every one of those is recognised here. */
const PROVIDER_OVERFLOW_PHRASES = [
	"context length",
	"context_length",
	"context window",
	"context size",
	"context overflow",
	"maximum context",
	"exceeds the context",
	"exceed the context",
	"exceeds the available context",
	"too many tokens",
	"too many input tokens",
	"prompt is too long",
	"prompt too long",
	"input is too long",
	"reduce the length"
];

/** Whether the prompt did not fit: the backend's own refusal, or a
 * provider's. The wider phrases count only in a 400, as in the backend:
 * "too many tokens" in a 429 is a rate limit. */
function isContextOverflow(raw: string): boolean {
	const lower = raw.toLowerCase();
	return (
		lower.includes("too long for the current context window") ||
		// also an error object inside a 200 response, which carries no status
		lower.includes("context length") ||
		lower.includes("exceeds the context") ||
		(lower.includes("external endpoint error (400):") &&
			PROVIDER_OVERFLOW_PHRASES.some((phrase) => lower.includes(phrase)))
	);
}

/**
 * Friendly copy for known backend error shapes, with an action the user
 * can take. Unknown errors fall back to the raw (normalized) message.
 *
 * The matched strings are the backend's exact rejections (src-tauri:
 * commands/ai.rs, models/state.rs, llm/, stt.rs, stt_apple.rs, voice.rs).
 * Order matters: the specific "Speech/Language model not downloaded"
 * checks must run before the generic "not downloaded yet" fallback, and
 * the context-window check before the generic external-endpoint one.
 */
export function describeError(error: unknown): DescribedError {
	const raw = normalizeApiError(error);
	if (raw.includes("Language model not downloaded")) {
		return {
			kind: "llm-missing",
			message: "No language model is downloaded yet.",
			action: "Open Settings > AI Models to download one, or connect an external AI server."
		};
	}
	if (raw.includes("Speech model not downloaded")) {
		return {
			kind: "stt-missing",
			message: "Brainstory needs a speech model before it can transcribe you.",
			action: "Open Settings > AI Models to download one, or switch to typing with the keyboard button."
		};
	}
	if (raw.includes("not downloaded yet")) {
		return {
			kind: "model-missing",
			message: "An AI model this needs is not downloaded yet.",
			action: "Open Settings > AI Models to download it."
		};
	}
	if (raw.includes("a model is already loading")) {
		return {
			kind: "model-loading",
			message: "The AI model is still loading.",
			action: "Give it a moment and try again."
		};
	}
	// the user pressed Cancel on a loading model: an outcome, no failure
	if (raw.includes("model load cancelled")) {
		return {
			kind: "load-cancelled",
			message: "Loading the AI model was cancelled.",
			action: "Try again when you want to load it."
		};
	}
	if (isGenerationCancelled(raw)) {
		return { kind: "cancelled", message: "Generation cancelled." };
	}
	// Before the external-endpoint check: a provider reports an overflow
	// as "external endpoint error (400): ...maximum context length...",
	// and the URL and key are not what needs changing then.
	if (isContextOverflow(raw)) {
		return {
			kind: "context-too-large",
			message: "This conversation or idea is longer than the model's context window.",
			action: "Raise the context window under Settings > AI Models, or use a shorter session."
		};
	}
	// external transcription (src-tauri/src/stt.rs transcribe_external)
	if (
		raw.includes("external STT") ||
		raw.includes("invalid STT response") ||
		raw.includes("external speech endpoint")
	) {
		return {
			kind: "external-speech",
			message: "The external speech endpoint did not respond properly.",
			action: "Check the speech URL and key in Settings > AI Models, or switch to the on-device speech model or to typing."
		};
	}
	if (raw.includes("external endpoint") || raw.includes("endpoint did not return")) {
		return {
			kind: "external-endpoint",
			message: "The external AI endpoint did not respond properly.",
			action: "Check the URL and key in Settings > AI Models, or fall back to the local model."
		};
	}
	if (raw.includes("speech recognition permission was denied")) {
		return {
			kind: "speech-permission",
			message: "Brainstory isn't allowed to use speech recognition.",
			action: "Allow it in System Settings > Privacy & Security > Speech Recognition, or switch to typing."
		};
	}
	// src-tauri/src/voice.rs MIC_ONLY_SILENCE: ahead of the generic case,
	// whose prefix it shares. The part after the dash is the backend's
	// own hint, worded for the platform (mute, microphone permission).
	const onlySilence = /the microphone delivered only silence(?: - (.+))?/.exec(raw);
	if (onlySilence) {
		const hint = onlySilence[1] ?? "check that it is not muted and that Brainstory may use it";
		return {
			kind: "no-audio",
			message: "The microphone delivered only silence.",
			action: `${hint.charAt(0).toUpperCase()}${hint.slice(1)}.`
		};
	}
	if (raw.includes("no audio captured") || raw.includes("no audio received")) {
		return {
			kind: "no-audio",
			message: "No audio was captured.",
			action: "Check that the right microphone is selected and try again."
		};
	}
	if (
		raw.includes("out of memory") ||
		raw.includes("failed to allocate") ||
		raw.includes("ggml_backend_alloc")
	) {
		return {
			kind: "out-of-memory",
			message: "The computer ran out of memory while running the AI model.",
			action: "Try a smaller model or a smaller context window under Settings > AI Models."
		};
	}
	// The local engine does not say "out of memory" itself: llama.cpp
	// logs the allocation failure and the wrapper only reports that no
	// context came back ("failed to create a 32768-token context for ..."
	// while loading, "failed to create context: ..." when rebuilding it)
	// or the decode status (-2 is ggml's allocation failure).
	if (/failed to create (?:a \d+-token )?context/.test(raw) || /Decode Error -2\b/.test(raw)) {
		return {
			kind: "out-of-memory",
			message: "The AI model could not get the memory it needs to run.",
			action: "Try a smaller model or a smaller context window under Settings > AI Models."
		};
	}
	if (
		raw.includes("failed its integrity check") ||
		raw.includes("does not match the pinned model")
	) {
		return {
			kind: "model-file-bad",
			message: "A downloaded model file is damaged or incomplete.",
			action: "Delete it under Settings > AI Models and download it again."
		};
	}
	if (raw.includes("database is locked") || raw.includes("database is busy")) {
		return {
			kind: "db-locked",
			message: "The local database was busy for a moment.",
			action: "Nothing was lost - try again."
		};
	}
	return { kind: "unknown", message: raw };
}

/** The raw error behind a description, for a collapsed
 * `<details>Details</details>` block: support can still see exactly
 * what the backend said. */
export function errorDetails(error: unknown): string {
	return normalizeApiError(error);
}
