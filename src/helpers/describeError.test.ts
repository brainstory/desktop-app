import { describe, expect, it } from "vitest";
import { describeError, errorDetails } from "./describeError";

// The raw strings below are the backend's exact rejections (src-tauri).
describe("describeError", () => {
	it("labels a missing language model as an LLM problem, not a speech one", () => {
		const d = describeError(
			"Language model not downloaded yet. Open Settings > AI Models to download one."
		);
		expect(d.kind).toBe("llm-missing");
		expect(d.message).not.toMatch(/speech|transcribe/i);
		expect(d.action).toMatch(/Settings > AI Models/);
	});

	it("labels a missing speech model", () => {
		const d = describeError(
			"Speech model not downloaded yet. Open Settings > AI Models to download one."
		);
		expect(d.kind).toBe("stt-missing");
		expect(d.message).toMatch(/speech model/i);
		expect(d.action).toMatch(/typing/);
	});

	it("labels any other not-downloaded model generically", () => {
		expect(describeError("model not downloaded yet").kind).toBe("model-missing");
	});

	it("recognises a model that is still loading", () => {
		const d = describeError("a model is already loading - try again in a moment");
		expect(d.kind).toBe("model-loading");
		expect(d.action).toMatch(/moment/);
	});

	it("recognises a cancelled generation", () => {
		expect(describeError("generation cancelled")).toEqual({
			kind: "cancelled",
			message: "Generation cancelled."
		});
	});

	it("recognises external endpoint failures", () => {
		expect(describeError("external endpoint stalled (no data for 60s)").kind).toBe(
			"external-endpoint"
		);
		expect(
			describeError("endpoint did not return an SSE stream (content-type text/html): x").kind
		).toBe("external-endpoint");
		expect(describeError("external endpoint rejected credentials (401)").kind).toBe(
			"external-endpoint"
		);
	});

	it("reports an external provider's context overflow as a context problem", () => {
		// src-tauri/src/llm/external.rs wraps the provider's 400 body
		const d = describeError(
			'external endpoint error (400): {"error":{"message":"This model\'s maximum context length is 4096 tokens."}}'
		);
		expect(d.kind).toBe("context-too-large");
		expect(d.action).toMatch(/context window/);
		expect(d.action).not.toMatch(/key/);
	});

	it.each([
		// llama.cpp server, OpenAI-style code, Anthropic-style, capitalised
		"the request exceeds the available context size, try increasing it",
		'{"error":{"code":"context_length_exceeded"}}',
		"prompt is too long: 210000 tokens > 200000 maximum",
		"Input is too long for requested model."
	])("recognises the provider overflow wording: %s", (body) => {
		expect(describeError(`external endpoint error (400): ${body}`).kind).toBe(
			"context-too-large"
		);
	});

	it.each([
		"external endpoint error (429): too many tokens per minute",
		"external endpoint error (400): Unsupported parameter: 'max_tokens' is not supported with this model."
	])("does not take every mention of tokens for an overflow: %s", (raw) => {
		expect(describeError(raw).kind).toBe("external-endpoint");
	});

	it("recognises external speech-to-text failures", () => {
		// src-tauri/src/stt.rs transcribe_external
		for (const raw of [
			"external STT error (401 Unauthorized)",
			"invalid STT response: expected value at line 1 column 1",
			"external STT returned no text",
			"external speech endpoint request failed: error sending request"
		]) {
			const d = describeError(raw);
			expect(d.kind).toBe("external-speech");
			expect(d.message).toMatch(/speech endpoint/);
			expect(d.action).toMatch(/Settings > AI Models/);
		}
	});

	it("explains the local engine's allocation failures as a memory problem", () => {
		// what src-tauri/src/llm/local.rs really returns (llama-cpp-2 texts)
		for (const raw of [
			"failed to create a 131072-token context for qwen3-4b (null reference from llama.cpp). The context window may be too large for this machine's memory; choose a smaller one under Settings > AI Models.",
			"failed to create context: null reference from llama.cpp",
			"prompt decode failed: Decode Error -2: unknown",
			"decode failed: Decode Error -2: unknown"
		]) {
			const d = describeError(raw);
			expect(d.kind).toBe("out-of-memory");
			expect(d.action).toContain("smaller context window");
		}
		// other decode statuses are not allocation failures
		expect(describeError("decode failed: Decode Error -1: unknown").kind).toBe("unknown");
		expect(describeError("decode failed: Decode Error -22: unknown").kind).toBe("unknown");
	});

	it("recognises a denied speech-recognition permission", () => {
		const d = describeError(
			"speech recognition permission was denied - allow it in System Settings > Privacy & Security > Speech Recognition"
		);
		expect(d.kind).toBe("speech-permission");
		expect(d.action).toMatch(/Privacy & Security/);
	});

	it("recognises an empty recording", () => {
		expect(describeError("no audio captured").kind).toBe("no-audio");
		expect(describeError("no audio received").kind).toBe("no-audio");
	});

	it.each([
		// src-tauri/src/voice.rs MIC_ONLY_SILENCE, per platform
		[
			"check that it is not muted and that Brainstory is allowed under System Settings > Privacy & Security > Microphone",
			"Check that it is not muted and that Brainstory is allowed under System Settings > Privacy & Security > Microphone."
		],
		[
			"check that it is not muted and that desktop apps are allowed under Settings > Privacy & security > Microphone",
			"Check that it is not muted and that desktop apps are allowed under Settings > Privacy & security > Microphone."
		],
		[
			"check that it is not muted and that the right input device is selected",
			"Check that it is not muted and that the right input device is selected."
		]
	])("keeps the mute and permission hint of a silent microphone: %s", (hint, action) => {
		expect(
			describeError(`no audio captured: the microphone delivered only silence - ${hint}`)
		).toEqual({
			kind: "no-audio",
			message: "The microphone delivered only silence.",
			action
		});
	});

	it("falls back to the raw message for anything else", () => {
		expect(describeError(new Error("disk full"))).toEqual({
			kind: "unknown",
			message: "disk full"
		});
	});

	describe("describeError extended catalogue", () => {
		it("explains out-of-memory with the smaller-model action", () => {
			const d = describeError("ggml_backend_alloc: out of memory");
			expect(d.kind).toBe("out-of-memory");
			expect(d.action).toContain("smaller model");
		});

		it.each([
			"download failed its integrity check (sha256 abc) - the file was corrupted in transit or changed upstream; please retry",
			"the copy in /models/x.gguf does not match the pinned model; delete it or re-download"
		])("explains a damaged model file: %s", (raw) => {
			const d = describeError(raw);
			expect(d.kind).toBe("model-file-bad");
			expect(d.action).toContain("download it again");
		});

		it("treats a cancelled model load as an outcome, not a failure", () => {
			const d = describeError("model load cancelled");
			expect(d.kind).toBe("load-cancelled");
			expect(d.message).not.toMatch(/fail/i);
		});

		it("explains a context overflow", () => {
			const d = describeError(
				"This idea is too long for the current context window. Raise it under Settings > AI Models."
			);
			expect(d.kind).toBe("context-too-large");
		});

		it("explains a locked database as transient", () => {
			const d = describeError("failed to save: database is locked");
			expect(d.kind).toBe("db-locked");
			expect(d.action).toContain("try again");
		});

		it("errorDetails keeps the raw backend text", () => {
			expect(errorDetails("database is locked")).toBe("database is locked");
		});
	});
});
