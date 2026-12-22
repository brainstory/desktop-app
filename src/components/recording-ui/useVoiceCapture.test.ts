import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";

import { captureListen, mockedListen, mockInvoke } from "@src/test/mock-tauri";
import { useVoiceCapture } from "./useVoiceCapture";

function callsTo(command: string) {
	return vi.mocked(invoke).mock.calls.filter(([c]) => c === command);
}

// the production wiring (RecordButton): the stop transcribes in the
// same call, so every test here goes through stop_and_transcribe
function renderCapture() {
	const callbacks = {
		onTranscribing: vi.fn(),
		onTranscript: vi.fn(),
		onTranscriptionError: vi.fn(),
		onStartError: vi.fn(),
		onTimeLimit: vi.fn(),
		onMicrophoneLost: vi.fn(),
		onRecordingStarted: vi.fn()
	};
	const hook = renderHook(() => {
		const [isRecording, setIsRecording] = useState(false);
		return { isRecording, ...useVoiceCapture({ isRecording, setIsRecording, ...callbacks }) };
	});
	return { ...hook, callbacks };
}

describe("useVoiceCapture", () => {
	afterEach(() => {
		vi.useRealTimers();
	});

	describe("a microphone lost while recording", () => {
		afterEach(() => {
			mockedListen.mockReset();
			mockedListen.mockImplementation(async () => () => {});
			vi.mocked(console.error).mockRestore();
		});

		it("ends the recording at once and transcribes what it has", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			const { emit } = captureListen();
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "until the headset died" })
			});
			const { result, callbacks } = renderCapture();
			// nothing is being recorded: not this page's business
			await act(async () => emit("voice-capture-failed", "gone"));
			expect(callbacks.onMicrophoneLost).not.toHaveBeenCalled();

			await act(() => result.current.toggleRecording());
			await act(async () => emit("voice-capture-failed", "gone"));
			expect(result.current.isRecording).toBe(false);
			expect(callbacks.onMicrophoneLost).toHaveBeenCalledTimes(1);
			expect(callbacks.onTranscript).toHaveBeenCalledWith("until the headset died");
			// a second report for the same capture changes nothing
			await act(async () => emit("voice-capture-failed", "gone"));
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		});

		it("notices a device that died before the start call returned", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			const { emit } = captureListen();
			mockInvoke({
				start_voice_capture: () => {
					emit("voice-capture-failed", "gone");
					return null;
				},
				stop_and_transcribe: () => ({ transcript: "" })
			});
			const { result, callbacks } = renderCapture();
			await act(() => result.current.toggleRecording());
			expect(callbacks.onMicrophoneLost).toHaveBeenCalledTimes(1);
			expect(result.current.isRecording).toBe(false);
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		});
	});

	it("starts the Rust-side capture", async () => {
		mockInvoke({
			stop_voice_capture: () => new ArrayBuffer(0),
			start_voice_capture: () => null
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		expect(callsTo("start_voice_capture")).toHaveLength(1);
		expect(result.current.isRecording).toBe(true);
		expect(result.current.status).toBe("recording");
		expect(callbacks.onRecordingStarted).toHaveBeenCalledTimes(1);
	});

	it("is 'starting', not 'recording', until the device has opened", async () => {
		let started!: (v: unknown) => void;
		mockInvoke({
			stop_voice_capture: () => new ArrayBuffer(0),
			start_voice_capture: () => new Promise((res) => (started = res))
		});
		const { result } = renderCapture();
		let toggling!: Promise<void>;
		act(() => {
			toggling = result.current.toggleRecording();
		});
		// the clock and the "recording" readout follow isRecording: they
		// must not run while nothing is captured yet
		expect(result.current.micStarting).toBe(true);
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("starting mic...");
		// a second press while the device opens does not open it twice
		await act(async () => {
			void result.current.toggleRecording();
		});
		expect(callsTo("start_voice_capture")).toHaveLength(1);
		await act(async () => {
			started(null);
			await toggling;
		});
		expect(result.current.micStarting).toBe(false);
		expect(result.current.isRecording).toBe(true);
	});

	it("releases the mic when unmounted while the start is still in flight", async () => {
		vi.useFakeTimers();
		let started!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => new Promise((res) => (started = res)),
			stop_voice_capture: () => new ArrayBuffer(0)
		});
		const { result, unmount } = renderCapture();
		let toggling!: Promise<void>;
		act(() => {
			toggling = result.current.toggleRecording();
		});
		unmount();
		await act(async () => {
			started(null);
			await toggling;
		});
		// stopped right away, not 4 minutes later
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
		await act(() => vi.advanceTimersByTimeAsync(300_000));
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
		expect(callsTo("stop_and_transcribe")).toHaveLength(0);
	});

	it("ends the recording state when the stop is issued, not when the transcript arrives", async () => {
		let finish!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => new Promise((res) => (finish = res))
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		let stopping!: Promise<void>;
		act(() => {
			stopping = result.current.toggleRecording();
		});
		// the mic is released: no live timer, stop button or countdown
		// for the seconds the transcription takes
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("idle");
		expect(callbacks.onTranscribing).toHaveBeenCalledTimes(1);
		expect(callbacks.onTranscript).not.toHaveBeenCalled();
		await act(async () => {
			finish({ transcript: "hello" });
			await stopping;
		});
		expect(callbacks.onTranscript).toHaveBeenCalledWith("hello");
		expect(callsTo("stop_and_transcribe")).toHaveLength(1);
	});

	it("auto-stops at the time limit through the same transcribing path as a manual stop", async () => {
		vi.useFakeTimers();
		let finish!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => new Promise((res) => (finish = res))
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(() => vi.advanceTimersByTimeAsync(239_000));
		expect(callsTo("stop_and_transcribe")).toHaveLength(0);
		await act(() => vi.advanceTimersByTimeAsync(1_000));
		expect(callbacks.onTimeLimit).toHaveBeenCalledTimes(1);
		expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		// while the auto-stopped audio is still being transcribed the
		// hook is already out of the recording state and has announced
		// the transcription
		expect(callbacks.onTranscribing).toHaveBeenCalledTimes(1);
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("idle");
		await act(async () => {
			finish({ transcript: "four minutes" });
			await Promise.resolve();
		});
		expect(callbacks.onTranscript).toHaveBeenCalledWith("four minutes");
		expect(result.current.status).toBe("idle");
	});

	it("reports a failed transcription and returns to idle", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => {
				throw "no audio captured";
			}
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(() => result.current.toggleRecording());
		expect(callbacks.onTranscriptionError).toHaveBeenCalledWith("no audio captured");
		expect(callbacks.onTranscript).not.toHaveBeenCalled();
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("idle");
	});

	it("drops the outcome of an abandoned transcription", async () => {
		let finish!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => new Promise((res) => (finish = res))
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		let stopping!: Promise<void>;
		act(() => {
			stopping = result.current.toggleRecording();
		});
		// the user cancelled; the backend lost the race and still
		// answers with the text
		act(() => result.current.abandonTranscription());
		await act(async () => {
			finish({ transcript: "cancelled words" });
			await stopping;
		});
		expect(callbacks.onTranscript).not.toHaveBeenCalled();
		expect(callbacks.onTranscriptionError).not.toHaveBeenCalled();
	});

	it("transcribes the kept recording again on a retry", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => {
				throw "connection reset";
			},
			retry_last_transcription: () => ({ transcript: "second time lucky" })
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(() => result.current.toggleRecording());
		expect(callbacks.onTranscriptionError).toHaveBeenCalledWith("connection reset");
		await act(() => result.current.retryTranscription());
		expect(callbacks.onTranscribing).toHaveBeenCalledTimes(2);
		expect(callbacks.onTranscript).toHaveBeenCalledWith("second time lucky");
		// the microphone was not involved again
		expect(callsTo("start_voice_capture")).toHaveLength(1);
		expect(callsTo("stop_and_transcribe")).toHaveLength(1);
	});

	it("releases the mic on pagehide during a recording", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_voice_capture: () => new ArrayBuffer(0)
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
		});
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
		// abandoned audio is never handed off for transcription
		expect(callsTo("stop_and_transcribe")).toHaveLength(0);
		expect(callbacks.onTranscribing).not.toHaveBeenCalled();
	});

	it("pagehide teardown is idempotent: a later unmount does not double-stop", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_voice_capture: () => new ArrayBuffer(0)
		});
		const { result, unmount } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
		});
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
		unmount();
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
	});

	it("leaves the recording state and says so when the page survives the teardown", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_voice_capture: () => new ArrayBuffer(0)
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
		});
		// no clock running over a released microphone, and not silently
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("idle");
		expect(callbacks.onTranscriptionError).toHaveBeenCalledTimes(1);
		expect(callbacks.onTranscriptionError).toHaveBeenCalledWith("not recording");
		// a second signal has nothing more to report
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
		});
		expect(callbacks.onTranscriptionError).toHaveBeenCalledTimes(1);
		// the next press records again; no stop the backend would reject
		await act(() => result.current.toggleRecording());
		expect(callsTo("stop_and_transcribe")).toHaveLength(0);
		expect(callsTo("start_voice_capture")).toHaveLength(2);
		expect(result.current.isRecording).toBe(true);
	});

	it("reports nothing on a pagehide while no recording is running", async () => {
		const { callbacks } = renderCapture();
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
		});
		expect(callbacks.onTranscriptionError).not.toHaveBeenCalled();
	});

	it("releases the mic when the start resolves after pagehide", async () => {
		vi.useFakeTimers();
		let started!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => new Promise((res) => (started = res)),
			stop_voice_capture: () => new ArrayBuffer(0)
		});
		const { result, callbacks } = renderCapture();
		let toggling!: Promise<void>;
		act(() => {
			toggling = result.current.toggleRecording();
		});
		await act(async () => {
			window.dispatchEvent(new Event("pagehide"));
			started(null);
			await toggling;
		});
		// stopped right away, not armed as a 4-minute recording on a
		// page that is already going away
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
		// and not left at "starting mic..." should the page stay
		expect(result.current.status).toBe("idle");
		expect(callbacks.onTranscriptionError).toHaveBeenCalledWith("not recording");
		await act(() => vi.advanceTimersByTimeAsync(300_000));
		expect(callsTo("stop_voice_capture")).toHaveLength(1);
	});

	it("keeps the reason of a failed start", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockInvoke({
			start_voice_capture: () => {
				throw "no microphone found";
			}
		});
		const { result, callbacks } = renderCapture();
		await act(() => result.current.toggleRecording());
		expect(callbacks.onStartError).toHaveBeenCalledWith("no microphone found");
		expect(callbacks.onTranscriptionError).not.toHaveBeenCalled();
		expect(result.current.micPermissionDenied).toBe(true);
		expect(result.current.startError).toBe("no microphone found");
		expect(result.current.isRecording).toBe(false);
		expect(result.current.status).toBe("idle");
		vi.mocked(console.error).mockRestore();
	});
});
