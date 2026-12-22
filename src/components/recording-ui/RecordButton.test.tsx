import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";

import { captureListen, mockedListen, mockInvoke } from "@src/test/mock-tauri";
import { CONVERSATION_STATE } from "@src/const";
import { STORAGE_KEYS } from "@src/tauri/commands";
import AudioRecorder from "./AudioRecorder";

/** a WAV-sized buffer (anything over the 44-byte header counts as audio) */
const wav = () => new ArrayBuffer(1000);

function callsTo(command: string) {
	return vi.mocked(invoke).mock.calls.filter(([c]) => c === command);
}

function renderRecorder(conversationState = CONVERSATION_STATE.Idle) {
	const props = {
		conversationState,
		getCoachResponse: vi.fn(async () => "sent" as const),
		onTranscript: vi.fn(),
		setIsTranscribing: vi.fn()
	};
	const view = render(<AudioRecorder {...props} />);
	return { ...view, props };
}

async function recordAndStop() {
	// fireEvent (not userEvent) so plain fake timers never stall
	// userEvent's internal pointer waits
	fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
	// flush the start's promise microtasks (RTL's findBy would never
	// poll under fake timers), then the stop button is simply there
	await act(async () => {});
	fireEvent.click(screen.getByRole("button", { name: "Stop recording" }));
	await act(async () => {});
}

describe("RecordButton", () => {
	afterEach(() => {
		vi.useRealTimers();
		// the input-mode preference must not leak between tests
		localStorage.clear();
	});

	it("announces recording start, stop and transcription to screen readers", async () => {
		let finish!: (v: unknown) => void;
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => new Promise((res) => (finish = res))
		});
		renderRecorder();
		const user = userEvent.setup();
		await user.click(screen.getByRole("button", { name: "Start recording" }));
		const started = await screen.findByText("Recording started");
		expect(started).toHaveAttribute("aria-live", "polite");
		expect(started).toHaveClass("sr-only");

		await user.click(screen.getByRole("button", { name: "Stop recording" }));
		// the one-shot call combines stop + transcription:
		// "Transcribing…" is the announcement for the whole combined wait
		expect(await screen.findByText("Transcribing…")).toHaveAttribute("aria-live", "polite");
		await act(async () => {
			finish({ transcript: "hello" });
			await Promise.resolve();
		});
		expect(screen.queryByText("Transcribing…")).not.toBeInTheDocument();
		expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		expect(screen.queryByText("Transcribing…")).not.toBeInTheDocument();
	});

	it("remembers the typed-input preference across mounts", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_voice_capture: wav
		});
		// a previous session chose typing
		localStorage.setItem(STORAGE_KEYS.inputMode, "text");
		const props = {
			conversationState: CONVERSATION_STATE.Idle,
			getCoachResponse: vi.fn(async () => "sent" as const),
			onTranscript: vi.fn(),
			setIsTranscribing: vi.fn()
		};
		const { unmount } = render(<AudioRecorder {...props} />);
		expect(screen.getByLabelText("Type your response")).toBeInTheDocument();

		// switch back to the microphone: the choice persists
		await userEvent.click(screen.getByText("Use the microphone"));
		expect(localStorage.getItem(STORAGE_KEYS.inputMode)).toBe("voice");
		unmount();
		cleanup();

		// a fresh mount starts on the microphone again
		render(<AudioRecorder {...props} />);
		expect(screen.getByRole("button", { name: "Start recording" })).toBeInTheDocument();

		// and a blocked mic defaults to typing even without a stored choice
		localStorage.removeItem(STORAGE_KEYS.inputMode);
		cleanup();
		render(<AudioRecorder {...props} micBlockedReason="Speech model needed" />);
		expect(screen.getByLabelText("Type your response")).toBeInTheDocument();

		// never leak the preference into the other tests
		localStorage.removeItem(STORAGE_KEYS.inputMode);
	});

	it("does not start the microphone from Space while typing mode is showing", async () => {
		mockInvoke({ start_voice_capture: () => null });
		localStorage.setItem(STORAGE_KEYS.inputMode, "text");
		renderRecorder();
		expect(screen.getByLabelText("Type your response")).toBeInTheDocument();
		// Space outside any field (e.g. to scroll the page): in typing
		// mode there is no mic button, so a capture started here would
		// record with nothing on screen showing it or able to stop it
		fireEvent.keyDown(document.body, { key: " " });
		await act(async () => {});
		expect(callsTo("start_voice_capture")).toHaveLength(0);
	});

	it("keeps the stop button on screen for the whole recording", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => ({ transcript: "hello" })
		});
		renderRecorder();
		expect(screen.getByText("Type instead")).toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
		await act(async () => {});
		// switching to typing mid-recording would unmount the mic button
		// while the capture keeps running: the switch waits for the stop
		expect(screen.queryByText("Type instead")).not.toBeInTheDocument();
		fireEvent.click(screen.getByRole("button", { name: "Stop recording" }));
		await act(async () => {});
		expect(screen.getByText("Type instead")).toBeInTheDocument();
	});

	it("says nothing was heard when the stop captured no speech", async () => {
		mockInvoke({
			start_voice_capture: () => null,
			stop_and_transcribe: () => ({ transcript: "" })
		});
		renderRecorder();
		await recordAndStop();
		// the combined stop+transcribe resolves at once: the visible
		// outcome is the nothing-heard message, not a stopped banner
		expect(await screen.findByText(/No speech was heard/)).toBeInTheDocument();
	});

	it("registers its keydown listener once across re-renders", async () => {
		// the Space/Escape shortcut reads live values through a ref, so
		// state changes (here: the parent's conversation state moving)
		// must not re-register the window listener
		const addSpy = vi.spyOn(window, "addEventListener");
		const keydownAdds = () => addSpy.mock.calls.filter(([type]) => type === "keydown").length;

		const first = renderRecorder(CONVERSATION_STATE.Idle);
		const baseline = keydownAdds();
		expect(baseline).toBeGreaterThanOrEqual(1);

		first.rerender(
			<AudioRecorder
				{...first.props}
				conversationState={CONVERSATION_STATE.WaitingForCoach}
			/>
		);
		first.rerender(
			<AudioRecorder
				{...first.props}
				conversationState={CONVERSATION_STATE.TranscribingUser}
			/>
		);
		expect(keydownAdds()).toBe(baseline);
		addSpy.mockRestore();
	});

	describe("keyboard shortcuts", () => {
		it("Space toggles the mic when no field has focus", async () => {
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "ok" })
			});
			renderRecorder();
			const user = userEvent.setup();
			await user.keyboard(" ");
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "start_voice_capture")
			).toHaveLength(1);
			await user.keyboard(" ");
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "stop_and_transcribe")
			).toHaveLength(1);
		});

		it("typing a space in the composer does not toggle the mic", async () => {
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "ok" })
			});
			renderRecorder();
			const user = userEvent.setup();
			await user.click(screen.getByText("Type instead"));
			const box = screen.getByLabelText("Type your response");
			await user.click(box);
			await user.keyboard("hi there ");
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "start_voice_capture")
			).toHaveLength(0);
			expect(box).toHaveValue("hi there ");
		});

		it("leaves Space to a focused button instead of starting the mic", async () => {
			mockInvoke({ start_voice_capture: () => null });
			const onClick = vi.fn();
			render(
				<>
					<button onClick={onClick}>Generate Summary & Save</button>
					<AudioRecorder
						conversationState={CONVERSATION_STATE.Idle}
						getCoachResponse={vi.fn(async () => "sent" as const)}
						onTranscript={vi.fn()}
						setIsTranscribing={vi.fn()}
					/>
				</>
			);
			const user = userEvent.setup();
			screen.getByRole("button", { name: "Generate Summary & Save" }).focus();
			await user.keyboard(" ");
			expect(onClick).toHaveBeenCalledTimes(1);
			expect(callsTo("start_voice_capture")).toHaveLength(0);
		});

		it("ignores auto-repeat and modifier chords", async () => {
			mockInvoke({
				stop_voice_capture: () => new ArrayBuffer(0),
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "ok" })
			});
			renderRecorder();
			fireEvent.keyDown(document.body, { key: " ", ctrlKey: true });
			fireEvent.keyDown(document.body, { key: " ", metaKey: true });
			fireEvent.keyDown(document.body, { key: " ", altKey: true });
			await act(async () => {});
			expect(callsTo("start_voice_capture")).toHaveLength(0);

			fireEvent.keyDown(document.body, { key: " " });
			await act(async () => {});
			expect(callsTo("start_voice_capture")).toHaveLength(1);
			// the key is still held: the repeats must not stop the
			// recording the first keydown started
			fireEvent.keyDown(document.body, { key: " ", repeat: true });
			fireEvent.keyDown(document.body, { key: " ", repeat: true });
			await act(async () => {});
			expect(callsTo("stop_and_transcribe")).toHaveLength(0);
		});

		it("Space stops a running recording even when starting one is blocked", async () => {
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "ok" })
			});
			const first = renderRecorder();
			fireEvent.keyDown(document.body, { key: " " });
			await act(async () => {});
			expect(screen.getByRole("button", { name: "Stop recording" })).toBeInTheDocument();
			// a model starts loading and the coach state moves on while
			// the mic is live: the stop must stay reachable
			first.rerender(
				<AudioRecorder
					{...first.props}
					modelLoading
					conversationState={CONVERSATION_STATE.WaitingForCoach}
				/>
			);
			expect(screen.getByRole("button", { name: "Stop recording" })).toHaveAttribute(
				"aria-disabled",
				"false"
			);
			fireEvent.keyDown(document.body, { key: " " });
			await act(async () => {});
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		});

		it("Escape cancels a pending transcription", async () => {
			let finish!: (v: unknown) => void;
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise((res) => (finish = res)),
				cancel_transcription: () => null
			});
			renderRecorder();
			const user = userEvent.setup();
			await user.click(screen.getByRole("button", { name: "Start recording" }));
			await user.click(screen.getByRole("button", { name: "Stop recording" }));
			expect(await screen.findByText("Transcribing…")).toBeInTheDocument();

			await user.keyboard("{Escape}");
			expect(callsTo("cancel_transcription")).toHaveLength(1);
			await act(async () => {
				finish({ transcript: "late" });
				await Promise.resolve();
			});
		});
	});

	describe("transcription", () => {
		it("cancels a pending transcription without an error banner", async () => {
			let fail!: (e: unknown) => void;
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise((_res, rej) => (fail = rej)),
				cancel_transcription: () => null
			});
			const { props } = renderRecorder();
			await recordAndStop();
			// the combined stop+transcribe is one call: the transcribing
			// state (and its cancel affordance) covers all of it
			expect(await screen.findByText("Transcribing…")).toBeInTheDocument();

			const user = userEvent.setup();
			await user.click(screen.getByRole("button", { name: "Cancel transcription" }));
			expect(callsTo("cancel_transcription")).toHaveLength(1);
			await waitFor(() => expect(props.setIsTranscribing).toHaveBeenLastCalledWith(false));

			// the pending invoke settles with the backend's cancel error:
			// no banner, no retry
			await act(async () => {
				fail("transcription cancelled");
				await Promise.resolve();
			});
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
		});

		it("does not retry a permanent transcription error", async () => {
			vi.useFakeTimers();
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "no audio received";
				}
			});
			renderRecorder();
			// plain fake timers: userEvent advances them per action, and
			// the waits below advance them explicitly
			await recordAndStop();
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(screen.getByRole("alert")).toHaveTextContent("No audio was captured.");
			await act(() => vi.advanceTimersByTimeAsync(2000));
			// one call, no retry (the error is permanent)
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
			vi.mocked(console.error).mockRestore();
		});

		it("offers to transcribe the kept recording again after a transient failure", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "connection reset";
				},
				retry_last_transcription: () => ({ transcript: "three minutes of speech" })
			});
			const { props } = renderRecorder();
			await recordAndStop();
			expect(await screen.findByRole("alert")).toBeInTheDocument();
			expect(props.onTranscript).not.toHaveBeenCalled();

			// the audio is still held by the backend: one click runs it
			// again, without the microphone
			fireEvent.click(screen.getByRole("button", { name: "Try again" }));
			await act(async () => {});
			expect(callsTo("retry_last_transcription")).toHaveLength(1);
			expect(callsTo("start_voice_capture")).toHaveLength(1);
			expect(props.onTranscript).toHaveBeenCalledWith("three minutes of speech");
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it.each([
			["the coach is replying", { conversationState: CONVERSATION_STATE.WaitingForCoach }],
			[
				"a message is about to be sent",
				{ conversationState: CONVERSATION_STATE.ReadyToSendUserTranscript }
			],
			["the summary is being written", { isDisabled: true }]
		])("holds the transcription retry while %s", async (_when, locked) => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "connection reset";
				},
				retry_last_transcription: () => ({ transcript: "second time lucky" })
			});
			const { props, rerender } = renderRecorder();
			await recordAndStop();
			rerender(<AudioRecorder {...props} {...locked} />);
			const retry = screen.getByRole("button", { name: "Try again" });
			expect(retry).toHaveAttribute("aria-disabled", "true");
			fireEvent.click(retry);
			await act(async () => {});
			expect(callsTo("retry_last_transcription")).toHaveLength(0);

			// the recording is still kept: the retry works once it is over
			rerender(<AudioRecorder {...props} />);
			fireEvent.click(screen.getByRole("button", { name: "Try again" }));
			await act(async () => {});
			expect(callsTo("retry_last_transcription")).toHaveLength(1);
			expect(props.onTranscript).toHaveBeenCalledWith("second time lucky");
			vi.mocked(console.error).mockRestore();
		});

		it("explains a microphone that was disconnected mid-recording", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			const { emit } = captureListen();
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "half a thought" })
			});
			const { props } = renderRecorder();
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			await act(async () => emit("voice-capture-failed", "gone"));
			expect(props.onTranscript).toHaveBeenCalledWith("half a thought");
			// stays up: it explains why this message ends where it does
			expect(screen.getByRole("alert")).toHaveTextContent("microphone was disconnected");
			mockedListen.mockReset();
			mockedListen.mockImplementation(async () => () => {});
			vi.mocked(console.error).mockRestore();
		});

		it("drops the kept recording when the error is dismissed instead", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "connection reset";
				},
				discard_last_transcription: () => null
			});
			renderRecorder();
			await recordAndStop();
			expect(await screen.findByRole("button", { name: "Try again" })).toBeInTheDocument();
			fireEvent.click(screen.getByRole("button", { name: "dismiss message" }));
			expect(callsTo("discard_last_transcription")).toHaveLength(1);
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("offers no retry for an error another attempt cannot fix", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "Speech model not downloaded yet";
				}
			});
			renderRecorder();
			await recordAndStop();
			expect(await screen.findByRole("alert")).toBeInTheDocument();
			expect(screen.queryByRole("button", { name: "Try again" })).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("explains a stop that found no recording instead of showing 'not recording'", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					throw "not recording";
				}
			});
			renderRecorder();
			await recordAndStop();
			const alert = await screen.findByRole("alert");
			expect(alert).toHaveTextContent("The recording had already stopped");
			expect(alert).not.toHaveTextContent(/^not recording/);
			expect(screen.queryByRole("button", { name: "Try again" })).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("releases the session when a pagehide ends the recording on a page that stays", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({ start_voice_capture: () => null, stop_voice_capture: wav });
			const { props } = renderRecorder();
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			await act(async () => {
				window.dispatchEvent(new Event("pagehide"));
			});
			expect(screen.getByRole("alert")).toHaveTextContent(
				"The recording had already stopped"
			);
			expect(screen.getByRole("button", { name: "Start recording" })).toBeInTheDocument();
			// what frees Finish, skip and edit in the session reducer
			expect(props.setIsTranscribing).toHaveBeenLastCalledWith(false);
			vi.mocked(console.error).mockRestore();
		});

		it("hands the transcript over before reporting the transcription as over", async () => {
			// the parent tells a spoken message from a typed one by the
			// transcription still being open when the message arrives,
			// and its reducer must see the message before the release
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "hello coach" })
			});
			const { props } = renderRecorder();
			await recordAndStop();
			expect(props.onTranscript).toHaveBeenCalledWith("hello coach");
			const handedOver = props.onTranscript.mock.invocationCallOrder[0];
			const released = props.setIsTranscribing.mock.invocationCallOrder.at(-1);
			expect(props.setIsTranscribing).toHaveBeenLastCalledWith(false);
			expect(handedOver).toBeLessThan(released!);
		});

		it("drops a transcript that arrives after the transcription was cancelled", async () => {
			let finish!: (v: unknown) => void;
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise((res) => (finish = res)),
				cancel_transcription: () => null
			});
			const { props } = renderRecorder();
			await recordAndStop();
			fireEvent.click(screen.getByRole("button", { name: "Cancel transcription" }));
			// the cancel lost the race in the backend: the text still comes
			await act(async () => {
				finish({ transcript: "cancelled words" });
				await Promise.resolve();
			});
			expect(props.onTranscript).not.toHaveBeenCalled();
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
		});

		it("leaves the recording state as soon as the stop is pressed", async () => {
			mockInvoke({
				stop_voice_capture: () => new ArrayBuffer(0),
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise(() => {}),
				cancel_transcription: () => null
			});
			renderRecorder();
			await recordAndStop();
			// transcription still running: no live clock, no stop button
			expect(screen.queryByText(/recording ·/)).not.toBeInTheDocument();
			expect(
				screen.queryByRole("button", { name: "Stop recording" })
			).not.toBeInTheDocument();
			expect(
				screen.getByRole("button", { name: "Cancel transcription" })
			).toBeInTheDocument();
			// after a cancel the mic starts a NEW recording instead of
			// sending a second stop the backend rejects
			fireEvent.click(screen.getByRole("button", { name: "Cancel transcription" }));
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			expect(callsTo("start_voice_capture")).toHaveLength(2);
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
		});

		it("enters the transcribing state when the time limit stops the recording", async () => {
			vi.useFakeTimers();
			let finish!: (v: unknown) => void;
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise((res) => (finish = res))
			});
			const { props } = renderRecorder();
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			await act(() => vi.advanceTimersByTimeAsync(240_000));
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
			expect(screen.getByRole("alert")).toHaveTextContent("4-minute limit");
			// exactly like a manual stop: transcribing, cancellable, and
			// no longer presented as a live recording
			expect(props.setIsTranscribing).toHaveBeenLastCalledWith(true);
			expect(screen.getByText("Transcribing…")).toBeInTheDocument();
			expect(
				screen.getByRole("button", { name: "Cancel transcription" })
			).toBeInTheDocument();
			expect(screen.queryByText(/recording ·/)).not.toBeInTheDocument();
			expect(
				screen.queryByRole("button", { name: "Stop recording" })
			).not.toBeInTheDocument();
			await act(async () => {
				finish({ transcript: "a long answer" });
				await Promise.resolve();
			});
			expect(props.onTranscript).toHaveBeenCalledWith("a long answer");
			// the idle caption, not a stale "recording"
			expect(screen.getByText("ready to listen · Space")).toBeInTheDocument();
		});

		it("says nothing was heard instead of sending an empty message", async () => {
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "  " })
			});
			const { props } = renderRecorder();
			await recordAndStop();
			expect(await screen.findByRole("alert")).toHaveTextContent("No speech was heard.");
			expect(props.onTranscript).not.toHaveBeenCalled();
			expect(props.setIsTranscribing).toHaveBeenLastCalledWith(false);
		});

		it("restarts the recording timer at 0:00 after a failed transcription", async () => {
			vi.useFakeTimers();
			vi.spyOn(console, "error").mockImplementation(() => {});
			let calls = 0;
			mockInvoke({
				stop_voice_capture: () => new ArrayBuffer(0),
				start_voice_capture: () => null,
				stop_and_transcribe: () => {
					calls += 1;
					if (calls === 1) throw "no audio received";
					return { transcript: "hello" };
				}
			});
			renderRecorder();
			// first recording runs long enough that a stale timer would
			// trigger the "almost reached" warning on the next one
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			// the clock starts once the device has opened
			await act(async () => {});
			await act(() => vi.advanceTimersByTimeAsync(215_000));
			expect(screen.getByText("recording · 3:35")).toBeInTheDocument();
			fireEvent.click(screen.getByRole("button", { name: "Stop recording" }));
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(screen.getByRole("alert")).toBeInTheDocument();

			// second recording: the readout starts at zero again...
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			expect(screen.getByText("recording · 0:00")).toBeInTheDocument();
			// ...the failed attempt's error does not hang over the new one...
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			// ...and the 4-minute warning is not carried over from the
			// failed attempt
			expect(screen.queryByText(/almost reached/)).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("ignores a transcript that arrives after the recorder unmounted", async () => {
			let finish!: (v: unknown) => void;
			mockInvoke({
				start_voice_capture: () => null,
				stop_and_transcribe: () => new Promise((res) => (finish = res))
			});
			const { props, unmount } = renderRecorder();
			await recordAndStop();
			expect(callsTo("stop_and_transcribe")).toHaveLength(1);
			unmount();
			await act(async () => {
				finish({ transcript: "too late" });
				await Promise.resolve();
			});
			expect(props.onTranscript).not.toHaveBeenCalled();
		});
	});

	describe("input mode", () => {
		const props = () => ({
			conversationState: CONVERSATION_STATE.Idle,
			getCoachResponse: vi.fn(async () => "sent" as const),
			onTranscript: vi.fn(),
			setIsTranscribing: vi.fn()
		});

		it("keeps the microphone through a passing block at mount", () => {
			const p = props();
			const view = render(
				<AudioRecorder
					{...p}
					micBlockedReason="Restoring your draft…"
					micBlockedTransient
				/>
			);
			expect(screen.queryByLabelText("Type your response")).not.toBeInTheDocument();
			view.rerender(<AudioRecorder {...p} />);
			expect(screen.getByRole("button", { name: "Start recording" })).toBeInTheDocument();
		});

		it("follows the block: voice again once a block present at mount clears", () => {
			const p = props();
			const view = render(<AudioRecorder {...p} micBlockedReason="Restoring your draft…" />);
			view.rerender(<AudioRecorder {...p} />);
			expect(screen.getByRole("button", { name: "Start recording" })).toBeInTheDocument();
		});

		it("keeps a composer in use, and its text, when the block clears", async () => {
			mockInvoke({ start_voice_capture: () => null });
			const p = props();
			const view = render(<AudioRecorder {...p} micBlockedReason="Speech model needed" />);
			const user = userEvent.setup();
			await user.type(screen.getByLabelText("Type your response"), "half a");
			view.rerender(<AudioRecorder {...p} />);
			const box = screen.getByLabelText("Type your response");
			expect(box).toHaveFocus();
			await user.keyboard(" sentence");
			expect(box).toHaveValue("half a sentence");
			expect(callsTo("start_voice_capture")).toHaveLength(0);
			// this session only: the stored preference is the person's own
			expect(localStorage.getItem(STORAGE_KEYS.inputMode)).toBeNull();
		});

		it("keeps a focused composer before the first letter is typed", async () => {
			const p = props();
			const view = render(<AudioRecorder {...p} micBlockedReason="Speech model needed" />);
			await userEvent.click(screen.getByLabelText("Type your response"));
			view.rerender(<AudioRecorder {...p} />);
			expect(screen.getByLabelText("Type your response")).toHaveFocus();
		});

		it("switches to typing when a lasting block arrives after mount", () => {
			const p = props();
			const view = render(<AudioRecorder {...p} />);
			expect(screen.getByRole("button", { name: "Start recording" })).toBeInTheDocument();
			view.rerender(<AudioRecorder {...p} micBlockedReason="Speech model needed" />);
			expect(screen.getByLabelText("Type your response")).toBeInTheDocument();
		});

		it("an explicit choice in this session wins over the blocked default", async () => {
			const p = props();
			render(<AudioRecorder {...p} micBlockedReason="Speech model needed" />);
			await userEvent.click(screen.getByText("Use the microphone"));
			expect(screen.getByText("Speech model needed")).toBeInTheDocument();
			expect(screen.queryByLabelText("Type your response")).not.toBeInTheDocument();
		});
	});

	describe("a failed start", () => {
		it("keeps saying why after the banner is dismissed", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => {
					throw "no microphone found";
				}
			});
			renderRecorder();
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			expect(screen.getByRole("alert")).toHaveTextContent("no microphone found");
			fireEvent.click(screen.getByRole("button", { name: "dismiss message" }));
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			// not replaced by advice about a permission that is granted
			expect(screen.getByText("no microphone found")).toBeInTheDocument();
			expect(screen.queryByText(/Allow microphone/)).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("does not retry the microphone while the coach is replying", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockInvoke({
				start_voice_capture: () => {
					throw "no microphone found";
				}
			});
			const first = renderRecorder();
			fireEvent.click(screen.getByRole("button", { name: "Start recording" }));
			await act(async () => {});
			first.rerender(
				<AudioRecorder
					{...first.props}
					conversationState={CONVERSATION_STATE.WaitingForCoach}
				/>
			);
			fireEvent.click(screen.getByRole("button", { name: "Try the microphone again" }));
			await act(async () => {});
			expect(callsTo("start_voice_capture")).toHaveLength(1);
			vi.mocked(console.error).mockRestore();
		});
	});
});
