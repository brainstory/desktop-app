import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ReactNode } from "react";

import { mockInvoke, mockedListen } from "@src/test/mock-tauri";
import { invoke } from "@tauri-apps/api/core";
import type { EventCallback } from "@tauri-apps/api/event";
import { cleanStores } from "nanostores";
import { $aiStatus } from "@components/global/aiStatusStore";
import { $downloads } from "@components/global/downloadStore";
import { SnackbarProvider } from "@ds/Snackbar";
import AiModelsCard from "./AiModelsCard";
import { useAiModels } from "./useAiModels";

/**
 * What the card shows AFTER an action: every test here drives the real
 * hook, the real stores and the real card against a backend stand-in
 * that changes its answers the way the Rust commands do.
 */

const aiSettings = {
	llmMode: "local",
	llmModel: "gemma",
	llmCtxTokens: 0,
	extLlmCtxTokens: 0,
	sttModel: "whisper-tiny-en",
	sttMode: "local",
	sttEngine: "whisper",
	sttLanguage: "en-US",
	noiseReduction: false,
	hfTokenSet: false,
	hfTokenHint: null as string | null,
	secretsPlaintext: false,
	secretsUnreadable: false,
	hfEndpoint: "",
	extLlmBaseUrl: "",
	extLlmApiKeySet: false,
	extLlmApiKeyHint: null as string | null,
	extLlmModel: "",
	extSttBaseUrl: "",
	extSttApiKeySet: false,
	extSttApiKeyHint: null as string | null,
	extSttModel: ""
};

const llmModel = {
	id: "gemma",
	label: "Gemma (light)",
	description: "desc",
	kind: "llm" as const,
	sizeBytes: 1,
	downloaded: true,
	active: true,
	downloading: false,
	paused: false,
	progress: null as number | null
};
const otherLlm = { ...llmModel, id: "qwen", label: "Qwen (big)", active: false };
const sttModel = {
	...llmModel,
	id: "whisper-tiny-en",
	label: "Whisper tiny (English)",
	kind: "stt" as const
};
const otherStt = { ...sttModel, id: "whisper-base", label: "Whisper base", active: false };

type Handlers = Record<string, (args: unknown) => unknown>;

function mockBackend(extra: Handlers = {}) {
	mockInvoke({
		get_ai_settings: () => aiSettings,
		list_models: () => ({ llm: [llmModel], stt: [sttModel] }),
		get_runtime_status: () => ({
			llm: { state: "ready", model_id: "gemma" },
			stt: { state: "ready", model_id: "whisper-tiny-en" }
		}),
		get_apple_stt_status: () => ({
			available: false,
			authorized: false,
			supportedLocales: [],
			installedLocales: []
		}),
		save_ai_settings: () => undefined,
		...extra
	});
}

const wrapper = ({ children }: { children: ReactNode }) => (
	<SnackbarProvider>{children}</SnackbarProvider>
);

function renderCard() {
	return render(<AiModelsCard />, { wrapper });
}

/** Capture the backend event handlers (the stores own the listeners). */
function captureListeners(): Record<string, EventCallback<unknown>[]> {
	cleanStores($downloads);
	const handlers: Record<string, EventCallback<unknown>[]> = {};
	mockedListen.mockImplementation(async (event, handler) => {
		(handlers[event] ??= []).push(handler);
		return () => {};
	});
	return handlers;
}

function emitDownload(handlers: Record<string, EventCallback<unknown>[]>, payload: unknown) {
	act(() => {
		for (const handler of handlers["model-download"] ?? []) {
			handler({ event: "model-download", id: 0, payload });
		}
	});
}

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (e: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

const savedAi = (): unknown[] =>
	vi
		.mocked(invoke)
		.mock.calls.filter(([cmd]) => cmd === "save_ai_settings")
		.map(([, args]) => (args as { ai: unknown }).ai);

afterEach(() => {
	$aiStatus.set({ llm: { state: "missing" }, stt: { state: "missing" } });
	cleanStores($downloads);
	mockedListen.mockReset();
	mockedListen.mockImplementation(async () => () => {});
});

describe("discarding a paused download", () => {
	it("leaves no paused row behind once the files are gone", async () => {
		const user = userEvent.setup();
		const handlers = captureListeners();
		const partial = { ...otherLlm, downloaded: false };
		let deleted = false;
		mockBackend({
			list_models: () => ({
				llm: [llmModel, { ...partial, paused: !deleted, progress: deleted ? null : 40 }],
				stt: [sttModel]
			}),
			// like the backend: the marker and the .part go, no event follows
			delete_model: () => {
				deleted = true;
				return null;
			}
		});
		renderCard();
		await screen.findByText("Qwen (big)");
		await waitFor(() => expect(handlers["model-download"]?.length ?? 0).toBe(1));
		emitDownload(handlers, { modelId: "qwen", kind: "progress", pct: 40 });
		emitDownload(handlers, { modelId: "qwen", kind: "paused", pct: 40 });
		expect(screen.getByRole("button", { name: "Resume" })).toBeInTheDocument();
		expect($downloads.get().paused).toHaveProperty("qwen");

		await user.click(screen.getByRole("button", { name: "Discard" }));
		await user.click(screen.getByRole("button", { name: /Really discard\?/ }));

		// the row is a plain "not downloaded" one again...
		expect(await screen.findByRole("button", { name: /^Download \(/ })).toBeInTheDocument();
		expect(screen.queryByRole("button", { name: "Resume" })).not.toBeInTheDocument();
		expect(screen.queryByText(/Paused/)).not.toBeInTheDocument();
		// ...and the shared store (the sidebar pill reads it) forgot it too
		expect($downloads.get().paused).not.toHaveProperty("qwen");
	});
});

describe("activating a model", () => {
	it("moves the external switch and the summary with the backend's new selection", async () => {
		const user = userEvent.setup();
		let current = {
			...aiSettings,
			llmMode: "external",
			extLlmBaseUrl: "http://localhost:11434"
		};
		let active = false;
		mockBackend({
			get_ai_settings: () => current,
			list_models: () => ({ llm: [{ ...llmModel, active }], stt: [sttModel] }),
			// apply_activation: the model becomes the local one AND the
			// mode switches to local
			activate_model: () => {
				current = { ...current, llmMode: "local", llmModel: "gemma" };
				active = true;
				return null;
			}
		});
		act(() => {
			$aiStatus.set({ llm: { state: "external" }, stt: { state: "ready" } });
		});
		renderCard();
		const sw = await screen.findByRole("switch", { name: "Use external LLM endpoint" });
		expect(sw).toHaveAttribute("aria-checked", "true");
		expect(screen.getByText(/External endpoint http:\/\/localhost:11434/)).toBeInTheDocument();
		// hidden while the external endpoint is in use
		expect(screen.queryByLabelText("Context window")).not.toBeInTheDocument();

		const llm = screen.getByRole("region", { name: /Language model/ });
		await user.click(await within(llm).findByRole("button", { name: "Use" }));

		await waitFor(() => expect(sw).toHaveAttribute("aria-checked", "false"));
		expect(screen.queryByText(/External endpoint http/)).not.toBeInTheDocument();
		expect(screen.getByLabelText("Context window")).toBeInTheDocument();
		// the click is acknowledged
		expect(await screen.findByText("Gemma (light) selected")).toBeInTheDocument();
		// nothing was written by the re-read
		expect(savedAi()).toEqual([]);
	});

	it("follows a selection moved by a finished download (the activated event)", async () => {
		const handlers = captureListeners();
		let current = { ...aiSettings };
		mockBackend({
			get_ai_settings: () => current,
			list_models: () => ({
				llm: [llmModel],
				stt: [sttModel, { ...otherStt, downloaded: true }]
			})
		});
		const { result } = renderHook(() => useAiModels(), { wrapper });
		await waitFor(() => expect(result.current.settings).not.toBeNull());
		await waitFor(() => expect(handlers["model-download"]?.length ?? 0).toBe(1));

		// an unsaved endpoint edit sits in the form
		act(() =>
			result.current.setSettings((prev) => prev && { ...prev, extSttBaseUrl: "http://x" })
		);
		current = { ...current, sttModel: "whisper-base" };
		emitDownload(handlers, { modelId: "whisper-base", kind: "activated" });

		await waitFor(() => expect(result.current.settings?.sttModel).toBe("whisper-base"));
		expect(result.current.savedSettings?.sttModel).toBe("whisper-base");
		// only the selection keys were merged
		expect(result.current.settings?.extSttBaseUrl).toBe("http://x");
		expect(result.current.savedSettings?.extSttBaseUrl).toBe("");
	});

	it("settles a failure recorded when turning the model on failed earlier", async () => {
		const user = userEvent.setup();
		const handlers = captureListeners();
		let active = false;
		mockBackend({
			list_models: () => ({ llm: [llmModel, { ...otherLlm, active }], stt: [sttModel] }),
			activate_model: () => {
				active = true;
				return null;
			}
		});
		renderCard();
		await screen.findByText("Qwen (big)");
		await waitFor(() => expect(handlers["model-download"]?.length ?? 0).toBe(1));
		emitDownload(handlers, {
			modelId: "qwen",
			kind: "load-error",
			message: "not enough memory"
		});
		const llm = screen.getByRole("region", { name: /Language model/ });
		// the file is on disk: this is a load failure, and it says so
		const alert = await within(llm).findByRole("alert");
		expect(alert.textContent).toBe("Downloaded, but turning it on failed: not enough memory");

		await user.click(within(llm).getByRole("button", { name: "Use" }));
		await waitFor(() => expect(within(llm).queryByRole("alert")).not.toBeInTheDocument());
		expect($downloads.get().failures).not.toHaveProperty("qwen");
	});

	/** The speech half of the backend: apply_explicit_activation makes the
	 * local engine transcribe, and list_models marks the configured model
	 * active unless Apple Speech is in charge. */
	function mockSpeechBackend(stored: Partial<typeof aiSettings>, appleAvailable: boolean) {
		let current = { ...aiSettings, ...stored };
		const active = (id: string) =>
			current.sttModel === id && !(appleAvailable && current.sttEngine !== "whisper");
		mockBackend({
			get_ai_settings: () => current,
			get_apple_stt_status: () => ({
				available: appleAvailable,
				authorized: appleAvailable,
				supportedLocales: ["en-US"],
				installedLocales: ["en-US"]
			}),
			list_models: () => ({
				llm: [llmModel],
				stt: [sttModel, otherStt].map((m) => ({ ...m, active: active(m.id) }))
			}),
			activate_model: (args) => {
				current = {
					...current,
					sttModel: (args as { modelId: string }).modelId,
					sttMode: "local",
					sttEngine: appleAvailable ? "whisper" : current.sttEngine
				};
				return null;
			}
		});
	}

	const speechRow = (label: string) =>
		within(screen.getByRole("region", { name: /Speech-to-text/ }))
			.getByText(label)
			.closest("div.border") as HTMLElement;

	it.each([
		["another model", "Whisper base"],
		["the fallback itself", "Whisper tiny (English)"]
	])("Use on %s takes transcription over from Apple Speech", async (_, label) => {
		const user = userEvent.setup();
		mockSpeechBackend({ sttEngine: "auto" }, true);
		renderCard();
		// the configured model is named for what it is
		await waitFor(() =>
			expect(
				within(speechRow("Whisper tiny (English)")).getByText("Fallback")
			).toBeInTheDocument()
		);
		expect(screen.getByText(/^Apple Speech on-device/)).toBeInTheDocument();
		expect(screen.getByRole("button", { name: "Auto" })).toHaveAttribute(
			"aria-pressed",
			"true"
		);

		await user.click(within(speechRow(label)).getByRole("button", { name: "Use" }));

		await waitFor(() =>
			expect(within(speechRow(label)).getByText("Active")).toBeInTheDocument()
		);
		expect(within(speechRow(label)).queryByRole("button", { name: "Use" })).toBeNull();
		expect(screen.queryByText("Fallback")).not.toBeInTheDocument();
		expect(screen.queryByText(/^Apple Speech on-device/)).not.toBeInTheDocument();
		expect(screen.getByText(new RegExp(`^Local ${label.split(" (")[0]}`))).toBeInTheDocument();
		expect(screen.getByRole("button", { name: "Local model" })).toHaveAttribute(
			"aria-pressed",
			"true"
		);
		expect(await screen.findByText(`${label} selected`)).toBeInTheDocument();
	});

	it.each([
		["another model", "Whisper base"],
		["the selected model", "Whisper tiny (English)"]
	])("Use on %s takes transcription over from the external endpoint", async (_, label) => {
		const user = userEvent.setup();
		mockSpeechBackend({ sttMode: "external", extSttBaseUrl: "http://localhost:9000" }, false);
		renderCard();
		const sw = await screen.findByRole("switch", { name: "Use external STT endpoint" });
		expect(sw).toHaveAttribute("aria-checked", "true");
		expect(screen.getByText("External endpoint http://localhost:9000")).toBeInTheDocument();
		await waitFor(() =>
			expect(
				within(speechRow("Whisper tiny (English)")).getByText("Selected")
			).toBeInTheDocument()
		);

		await user.click(within(speechRow(label)).getByRole("button", { name: "Use" }));

		await waitFor(() => expect(sw).toHaveAttribute("aria-checked", "false"));
		expect(screen.queryByText("External endpoint http://localhost:9000")).toBeNull();
		await waitFor(() =>
			expect(within(speechRow(label)).getByText("Active")).toBeInTheDocument()
		);
		expect(screen.queryByText("Selected")).not.toBeInTheDocument();
	});
});

describe("the download mirror field", () => {
	it("can be cleared again after a mirror was saved", async () => {
		const user = userEvent.setup();
		let current = { ...aiSettings };
		mockBackend({
			get_ai_settings: () => current,
			save_ai_settings: (args) => {
				const { ai } = args as { ai: { hfEndpoint?: string } };
				if (ai.hfEndpoint !== undefined) {
					// the backend trims and drops a trailing slash
					current = { ...current, hfEndpoint: ai.hfEndpoint.trim().replace(/\/+$/, "") };
				}
				return undefined;
			}
		});
		renderCard();
		const input = await screen.findByLabelText(/download endpoint/i);
		const save = within(input.parentElement!).getByRole("button", { name: "Save" });
		await user.type(input, "https://hf-mirror.com/");
		await user.click(save);

		// the field follows what was stored, and is clean against it
		await waitFor(() => expect(input).toHaveValue("https://hf-mirror.com"));
		expect(save).toBeDisabled();

		// going back to huggingface.co: clearing must be saveable
		await user.clear(input);
		expect(save).toBeEnabled();
		await user.click(save);
		await waitFor(() => expect(savedAi()).toContainEqual({ hfEndpoint: "" }));
		await waitFor(() => expect(save).toBeDisabled());
		expect(current.hfEndpoint).toBe("");
	});
});

describe("the unencrypted-keys warning", () => {
	it("appears with the first key stored in plaintext and goes with the last", async () => {
		const user = userEvent.setup();
		let current = { ...aiSettings };
		mockBackend({
			get_ai_settings: () => current,
			save_ai_settings: (args) => {
				const { ai } = args as { ai: { hfToken?: string } };
				if (ai.hfToken !== undefined) {
					const stored = ai.hfToken !== "";
					// no keychain here: the key lands in the database
					current = {
						...current,
						hfTokenSet: stored,
						hfTokenHint: stored ? "••••hf42" : null,
						secretsPlaintext: stored
					};
				}
				return undefined;
			}
		});
		renderCard();
		const input = await screen.findByLabelText(/HuggingFace access token/);
		expect(screen.queryByText("Stored keys are not encrypted")).not.toBeInTheDocument();

		await user.type(input, "hf_secret");
		await user.click(screen.getByRole("button", { name: "Save Token" }));
		expect(await screen.findByText("Stored keys are not encrypted")).toBeInTheDocument();

		await user.click(await screen.findByRole("button", { name: "Remove" }));
		await user.click(screen.getByRole("button", { name: /Really remove\?/ }));
		await waitFor(() =>
			expect(screen.queryByText("Stored keys are not encrypted")).not.toBeInTheDocument()
		);
	});
});

describe("the external LLM endpoint form", () => {
	const external = {
		...aiSettings,
		llmMode: "external",
		extLlmBaseUrl: "http://localhost:11434"
	};

	it("switches back to the local model when the URL in use is removed", async () => {
		const user = userEvent.setup();
		mockBackend({ get_ai_settings: () => external });
		renderCard();
		const sw = await screen.findByRole("switch", { name: "Use external LLM endpoint" });
		expect(sw).toHaveAttribute("aria-checked", "true");

		await user.clear(screen.getByLabelText("LLM base URL"));
		await user.click(screen.getByRole("button", { name: "Save LLM endpoint" }));

		// one save carries both: no window with "external" and no URL
		await waitFor(() => expect(savedAi()).toEqual([{ extLlmBaseUrl: "", llmMode: "local" }]));
		await waitFor(() => expect(sw).toHaveAttribute("aria-checked", "false"));
		expect(
			await screen.findByText(/LLM endpoint removed - switched back to the model/)
		).toBeInTheDocument();
		expect(screen.queryByText(/External endpoint/, { selector: "p" })).toBeNull();
	});

	it("keeps the mode when the URL is only changed, or cleared while local", async () => {
		const user = userEvent.setup();
		mockBackend({ get_ai_settings: () => ({ ...external, llmMode: "local" }) });
		renderCard();
		const url = await screen.findByLabelText("LLM base URL");
		await user.clear(url);
		await user.click(screen.getByRole("button", { name: "Save LLM endpoint" }));
		await waitFor(() => expect(savedAi()).toEqual([{ extLlmBaseUrl: "" }]));
	});

	it("shows a running test and does not start a second one", async () => {
		const user = userEvent.setup();
		const test = deferred<string>();
		mockBackend({ get_ai_settings: () => external, test_llm_endpoint: () => test.promise });
		renderCard();
		const llm = await screen.findByRole("region", { name: /Language model/ });
		await user.click(within(llm).getByRole("button", { name: "Test LLM endpoint" }));

		const running = within(llm).getByRole("button", { name: "Testing…" });
		expect(running).toBeDisabled();
		await user.click(running);
		expect(
			vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === "test_llm_endpoint")
		).toHaveLength(1);

		await act(async () => test.resolve("endpoint OK"));
		expect(await screen.findByText("endpoint OK")).toBeInTheDocument();
		expect(within(llm).getByRole("button", { name: "Test LLM endpoint" })).toBeEnabled();
	});

	it("locks Save while its save is pending", async () => {
		const user = userEvent.setup();
		const save = deferred<undefined>();
		mockBackend({ get_ai_settings: () => external, save_ai_settings: () => save.promise });
		renderCard();
		await user.type(await screen.findByLabelText("LLM model"), "llama3");
		await user.click(screen.getByRole("button", { name: "Save LLM endpoint" }));
		const saving = screen.getByRole("button", { name: "Saving…" });
		expect(saving).toBeDisabled();
		// Test waits for the save as well
		expect(screen.getByRole("button", { name: "Test LLM endpoint" })).toBeDisabled();
		await act(async () => save.resolve(undefined));
		expect(await screen.findByText("LLM endpoint saved")).toBeInTheDocument();
		expect(savedAi()).toHaveLength(1);
	});
});

describe("what's being used right now", () => {
	it("describes the stored endpoint, not the one being typed", async () => {
		const user = userEvent.setup();
		mockBackend({
			get_ai_settings: () => ({
				...aiSettings,
				llmMode: "external",
				extLlmBaseUrl: "http://localhost:11434"
			})
		});
		renderCard();
		const url = await screen.findByLabelText("LLM base URL");
		await user.type(url, "/v2-not-saved");
		expect(
			screen.getByText("External endpoint http://localhost:11434 (default model)")
		).toBeInTheDocument();
	});

	it("keeps the no-model banner while a URL is only typed", async () => {
		const user = userEvent.setup();
		mockBackend({
			list_models: () => ({
				llm: [{ ...llmModel, downloaded: false, active: false }],
				stt: [sttModel]
			}),
			get_runtime_status: () => ({ llm: { state: "missing" }, stt: { state: "ready" } })
		});
		renderCard();
		expect(await screen.findByText("No language model is set up yet")).toBeInTheDocument();
		const llm = screen.getByRole("region", { name: /Language model/ });
		await user.click(within(llm).getByText("External LLM endpoint"));
		await user.type(within(llm).getByLabelText("LLM base URL"), "h");
		expect(screen.getByText("No language model is set up yet")).toBeInTheDocument();
	});

	it("takes a local model's state from the engine, not from the file being there", async () => {
		mockBackend();
		act(() => {
			$aiStatus.set({
				llm: { state: "ready", model_id: "gemma" },
				stt: { state: "ready", model_id: "whisper-tiny-en" }
			});
		});
		renderCard();
		await screen.findByText("Local Gemma (light) (ready)");
		act(() => {
			$aiStatus.set({
				llm: { state: "error", model_id: "gemma", error: "llm exploded" },
				stt: { state: "loading", model_id: "whisper-tiny-en" }
			});
		});
		expect(screen.getByText("Local Gemma (light) (failed to load)")).toBeInTheDocument();
		expect(screen.getByText("Local Whisper tiny (English) (loading…)")).toBeInTheDocument();
		expect(screen.queryByText(/\(ready\)/)).not.toBeInTheDocument();
	});

	it("does not call a load the user cancelled a failure", async () => {
		mockBackend();
		act(() => {
			$aiStatus.set({
				llm: { state: "error", model_id: "gemma", error: "model load cancelled" },
				stt: { state: "ready", model_id: "whisper-tiny-en" }
			});
		});
		renderCard();
		expect(await screen.findByText("Local Gemma (light) (not loaded)")).toBeInTheDocument();
		expect(screen.queryByText(/failed to load/)).not.toBeInTheDocument();
	});

	it("reads nothing as missing before the engines reported in", async () => {
		// the status read never answers: the store keeps its placeholders
		mockBackend({ get_runtime_status: () => new Promise(() => {}) });
		act(() => {
			$aiStatus.set({ llm: { state: "missing" }, stt: { state: "missing" }, loaded: false });
		});
		renderCard();
		await screen.findByText("Local Gemma (light) (checking…)");
		expect(screen.queryByText("No language model is set up yet")).not.toBeInTheDocument();
		expect(screen.queryByText("No speech-to-text model is set up yet")).toBeNull();
		expect(screen.queryByText("Not downloaded")).not.toBeInTheDocument();
		expect(screen.getAllByText("Checking…")).toHaveLength(2);

		// once reported, a missing engine is said to be missing
		act(() => {
			$aiStatus.set({ llm: { state: "missing" }, stt: { state: "ready" }, loaded: true });
		});
		expect(screen.getByText("No language model is set up yet")).toBeInTheDocument();
		expect(screen.getByText("Not downloaded")).toBeInTheDocument();
	});
});

describe("useAiModels.save with overlapping saves", () => {
	async function setup(saves: ReturnType<typeof deferred<undefined>>[]) {
		const queue = [...saves];
		mockBackend({ save_ai_settings: () => queue.shift()!.promise });
		const hook = renderHook(() => useAiModels(), { wrapper });
		await waitFor(() => expect(hook.result.current.settings).not.toBeNull());
		return hook.result;
	}

	it("a late failure of an older save does not undo a newer confirmed one", async () => {
		const first = deferred<undefined>();
		const second = deferred<undefined>();
		const result = await setup([first, second]);
		act(() => result.current.save({ llmCtxTokens: 32768 }));
		act(() => result.current.save({ llmCtxTokens: 65536 }));
		await act(async () => second.resolve(undefined));
		await act(async () => first.reject(new Error("first failed")));

		expect(result.current.settings?.llmCtxTokens).toBe(65536);
		expect(result.current.savedSettings?.llmCtxTokens).toBe(65536);
	});

	it("two failures fall back to the stored value, never to an unsaved one", async () => {
		const first = deferred<undefined>();
		const second = deferred<undefined>();
		const result = await setup([first, second]);
		act(() => result.current.save({ llmCtxTokens: 32768 }));
		act(() => result.current.save({ llmCtxTokens: 65536 }));
		await act(async () => first.reject(new Error("first failed")));
		// the newer save is still out: its optimistic value stays
		expect(result.current.settings?.llmCtxTokens).toBe(65536);
		await act(async () => second.reject(new Error("second failed")));

		// 32k was never stored: back to what the backend has
		expect(result.current.settings?.llmCtxTokens).toBe(0);
		expect(result.current.savedSettings?.llmCtxTokens).toBe(0);
	});

	it("a failure after an earlier success returns to that success", async () => {
		const first = deferred<undefined>();
		const second = deferred<undefined>();
		const result = await setup([first, second]);
		act(() => result.current.save({ llmCtxTokens: 32768 }));
		await act(async () => first.resolve(undefined));
		act(() => result.current.save({ llmCtxTokens: 65536 }));
		await act(async () => second.reject(new Error("second failed")));

		expect(result.current.settings?.llmCtxTokens).toBe(32768);
		// an unrelated key is untouched by the revert
		expect(result.current.settings?.sttEngine).toBe("whisper");
	});

	it("an older save landing after the newer one failed is what shows", async () => {
		const first = deferred<undefined>();
		const second = deferred<undefined>();
		const result = await setup([first, second]);
		act(() => result.current.save({ llmCtxTokens: 32768 }));
		act(() => result.current.save({ llmCtxTokens: 65536 }));
		await act(async () => second.reject(new Error("second failed")));
		await act(async () => first.resolve(undefined));

		// the backend has the older choice, and the select says so
		expect(result.current.settings?.llmCtxTokens).toBe(32768);
		expect(result.current.savedSettings?.llmCtxTokens).toBe(32768);
	});
});

describe("a model listing that is older than the last download event", () => {
	it("does not bring a cancelled download back", async () => {
		const handlers = captureListeners();
		const downloading = { ...otherLlm, downloaded: false, downloading: true, progress: 30 };
		const listings: ReturnType<typeof deferred<unknown>>[] = [];
		mockBackend({
			list_models: () => {
				const listing = deferred<unknown>();
				listings.push(listing);
				return listing.promise;
			}
		});
		const { result } = renderHook(() => useAiModels(), { wrapper });
		await waitFor(() => expect(listings).toHaveLength(1));
		await act(async () =>
			listings[0]!.resolve({ llm: [llmModel, downloading], stt: [sttModel] })
		);
		await waitFor(() => expect(result.current.downloadProgress).toHaveProperty("qwen"));
		await waitFor(() => expect(handlers["model-download"]?.length ?? 0).toBe(1));

		// a listing is requested: the backend snapshots "qwen is running"...
		act(() => result.current.refreshModels());
		expect(listings).toHaveLength(2);
		// ...the user cancels while it still checks files...
		emitDownload(handlers, { modelId: "qwen", kind: "cancelled" });
		expect(result.current.downloadProgress).not.toHaveProperty("qwen");
		// ...and the stale answer arrives last
		await act(async () =>
			listings[1]!.resolve({ llm: [llmModel, downloading], stt: [sttModel] })
		);
		await waitFor(() => expect(result.current.models.llm).toHaveLength(2));
		expect(result.current.downloadProgress).not.toHaveProperty("qwen");
		expect($downloads.get().active).not.toHaveProperty("qwen");

		// a listing requested AFTER the event is trusted again
		act(() => result.current.refreshModels());
		await act(async () =>
			listings[2]!.resolve({ llm: [llmModel, downloading], stt: [sttModel] })
		);
		await waitFor(() => expect(result.current.downloadProgress).toHaveProperty("qwen"));
	});
});
